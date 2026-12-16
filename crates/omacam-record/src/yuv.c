/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * Private recording filter. The shift, zoom and row padding select a
 * window directly in the input buffer. The downstream caps fix the size.
 * Use the BT.709 limited-range matrix and signal it to the encoder.
 */
#include <gst/video/gstvideofilter.h>
#include <libyuv/convert.h>
#include <libyuv/convert_from_argb.h>
#include <libyuv/scale.h>

typedef struct {
    guint left, right, top, bottom;
} Window;

typedef struct {
    GstVideoFilter parent;
    Window crop;
    guint8 *scratch;
    gsize capacity;
} OmacamYuv;

typedef GstVideoFilterClass OmacamYuvClass;

G_DEFINE_TYPE(OmacamYuv, omacam_yuv, GST_TYPE_VIDEO_FILTER)

#define DIMENSIONS "width=(int)[2,8192],height=(int)[2,8192]"
static GstStaticPadTemplate sink = GST_STATIC_PAD_TEMPLATE("sink", GST_PAD_SINK,
    GST_PAD_ALWAYS, GST_STATIC_CAPS("video/x-raw,format=(string){BGRx,RGBx,BGR,RGB}," DIMENSIONS));
static GstStaticPadTemplate src = GST_STATIC_PAD_TEMPLATE("src", GST_PAD_SRC,
    GST_PAD_ALWAYS, GST_STATIC_CAPS("video/x-raw,format=I420,colorimetry=bt709,"
                                  "pixel-aspect-ratio=(fraction)1/1," DIMENSIONS));

static GstCaps *transform_caps(GstBaseTransform *base, GstPadDirection direction,
                               GstCaps *caps, GstCaps *filter)
{
    GstPad *other = direction == GST_PAD_SINK ? GST_BASE_TRANSFORM_SRC_PAD(base)
                                              : GST_BASE_TRANSFORM_SINK_PAD(base);
    GstCaps *target = gst_pad_get_pad_template_caps(other);
    GstCaps *copy = gst_caps_copy(caps);

    /* Preserve timing, including the recorder's variable frame rate. */
    for (guint i = 0; i < gst_caps_get_size(copy); i++)
        gst_structure_remove_fields(gst_caps_get_structure(copy, i),
            "format", "width", "height", "colorimetry", "chroma-site",
            "pixel-aspect-ratio", NULL);
    GstCaps *result = gst_caps_intersect(copy, target);
    gst_caps_unref(copy);
    gst_caps_unref(target);
    if (filter) {
        GstCaps *limited = gst_caps_intersect_full(filter, result, GST_CAPS_INTERSECT_FIRST);
        gst_caps_unref(result);
        result = limited;
    }
    return result;
}

/* Update all four edges together. Moving a fixed-size view inside a
 * padded camera frame requires no intermediate RGB image or caps event. */
static void set_property(GObject *obj, guint id, const GValue *value, GParamSpec *spec)
{
    OmacamYuv *self = (OmacamYuv *)obj;
    if (id != 1) {
        G_OBJECT_WARN_INVALID_PROPERTY_ID(obj, id, spec);
        return;
    }

    const GstStructure *s = g_value_get_boxed(value);
    Window crop = {0};
    if (s && (!gst_structure_get_uint(s, "left", &crop.left) ||
              !gst_structure_get_uint(s, "right", &crop.right) ||
              !gst_structure_get_uint(s, "top", &crop.top) ||
              !gst_structure_get_uint(s, "bottom", &crop.bottom))) {
        /* Fail closed if a malformed crop reaches the streaming thread. */
        crop.left = G_MAXUINT;
    }
    GST_OBJECT_LOCK(self);
    self->crop = crop;
    GST_OBJECT_UNLOCK(self);
}

static GstFlowReturn transform_frame(GstVideoFilter *filter, GstVideoFrame *in,
                                     GstVideoFrame *out)
{
    OmacamYuv *self = (OmacamYuv *)filter;
    GST_OBJECT_LOCK(self);
    const Window crop = self->crop;
    GST_OBJECT_UNLOCK(self);
    const guint iw = GST_VIDEO_FRAME_WIDTH(in), ih = GST_VIDEO_FRAME_HEIGHT(in);
    if (crop.left >= iw || crop.right >= iw - crop.left ||
        crop.top >= ih || crop.bottom >= ih - crop.top)
        return GST_FLOW_ERROR;
    const int w = iw - crop.left - crop.right, h = ih - crop.top - crop.bottom;
    const int ow = GST_VIDEO_FRAME_WIDTH(out), oh = GST_VIDEO_FRAME_HEIGHT(out);
    const gboolean resize = w != ow || h != oh;
    const int cw = (w + 1) / 2;
    const gsize pixels = (gsize)w * h;
    const gsize chroma = (gsize)cw * ((h + 1) / 2);
    guint8 *y = GST_VIDEO_FRAME_PLANE_DATA(out, 0);
    guint8 *u = GST_VIDEO_FRAME_PLANE_DATA(out, 1);
    guint8 *v = GST_VIDEO_FRAME_PLANE_DATA(out, 2);
    const int ys = GST_VIDEO_FRAME_PLANE_STRIDE(out, 0);
    const int us = GST_VIDEO_FRAME_PLANE_STRIDE(out, 1);
    const int vs = GST_VIDEO_FRAME_PLANE_STRIDE(out, 2);

    const GstVideoFormat fmt = GST_VIDEO_FRAME_FORMAT(in);
    const gboolean packed24 = fmt == GST_VIDEO_FORMAT_BGR || fmt == GST_VIDEO_FORMAT_RGB;
    const gsize rgb_size = packed24 ? 4 * pixels : 0;
    const gsize size = rgb_size + (resize ? pixels + 2 * chroma : 0);

    /* The usual BGRx input needs just the intermediate I420 image.
     * Keep scratch space across frames and zoom changes. */
    if (size > self->capacity) {
        guint8 *buf = g_try_realloc(self->scratch, size);
        if (!buf)
            return GST_FLOW_ERROR;
        self->scratch = buf;
        self->capacity = size;
    }

    const guint8 *rgb = GST_VIDEO_FRAME_PLANE_DATA(in, 0);
    int stride = GST_VIDEO_FRAME_PLANE_STRIDE(in, 0);
    const int bpp = packed24 ? 3 : 4;
    if (stride < (int)iw * bpp)
        return GST_FLOW_ERROR;
    rgb += (gsize)crop.top * stride + crop.left * bpp;
    if (packed24) {
        /* The matrix converter takes four-byte pixels. */
        int (*expand)(const uint8_t *, int, uint8_t *, int, int, int) =
            fmt == GST_VIDEO_FORMAT_RGB ? RAWToARGB : RGB24ToARGB;
        if (expand(rgb, stride, self->scratch, w * 4, w, h))
            return GST_FLOW_ERROR;
        rgb = self->scratch;
        stride = w * 4;
    }

    /* libyuv names the 32-bit formats in register order. */
    const struct ArgbConstants *matrix =
        fmt == GST_VIDEO_FORMAT_RGBx ? &kAbgrH709Constants : &kArgbH709Constants;
    guint8 *tmp = resize ? self->scratch + rgb_size : NULL;
    if (ARGBToI420Matrix(rgb, stride, resize ? tmp : y, resize ? w : ys,
                         resize ? tmp + pixels : u, resize ? cw : us,
                         resize ? tmp + pixels + chroma : v, resize ? cw : vs,
                         matrix, w, h))
        return GST_FLOW_ERROR;
    if (resize && I420Scale(tmp, w, tmp + pixels, cw,
                           tmp + pixels + chroma, cw, w, h,
                           y, ys, u, us, v, vs, ow, oh, kFilterBox))
        return GST_FLOW_ERROR;
    return GST_FLOW_OK;
}

static void finalize(GObject *obj)
{
    g_free(((OmacamYuv *)obj)->scratch);
    G_OBJECT_CLASS(omacam_yuv_parent_class)->finalize(obj);
}

static void omacam_yuv_class_init(OmacamYuvClass *klass)
{
    GstElementClass *element = GST_ELEMENT_CLASS(klass);
    gst_element_class_set_static_metadata(element, "Omacam I420 converter",
        "Filter/Converter/Video", "Convert and scale packed camera frames", "Omacam");
    gst_element_class_add_static_pad_template(element, &sink);
    gst_element_class_add_static_pad_template(element, &src);
    G_OBJECT_CLASS(klass)->finalize = finalize;
    G_OBJECT_CLASS(klass)->set_property = set_property;
    g_object_class_install_property(G_OBJECT_CLASS(klass), 1,
        g_param_spec_boxed("crop", "Crop", "Pixels removed from each edge",
                           GST_TYPE_STRUCTURE, G_PARAM_WRITABLE | G_PARAM_STATIC_STRINGS));
    GST_BASE_TRANSFORM_CLASS(klass)->transform_caps = transform_caps;
    GST_VIDEO_FILTER_CLASS(klass)->transform_frame = transform_frame;
}

static void omacam_yuv_init(OmacamYuv *self)
{
    (void)self;
}

gboolean omacam_register_yuv(void)
{
    return gst_element_register(NULL, "omacamyuv", GST_RANK_NONE, omacam_yuv_get_type());
}
