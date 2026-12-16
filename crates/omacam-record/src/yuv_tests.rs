// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn converts_all_camera_layouts_to_limited_range_i420() {
    init().unwrap();
    assert!(use_libyuv(Codec::X264));
    assert!(!use_libyuv(Codec::OpenH264));
    assert!(!use_libyuv(Codec::Vp8));
    // GStreamer aligns packed rows to four bytes. The second case needs
    // chroma rounding and row padding on RGB24, the last needs upscaling.
    for (w, h) in [(8usize, 4usize), (13, 7), (4, 2)] {
        for (format, red) in [
            ("BGRx", &[0u8, 0, 255, 93][..]),
            ("RGBx", &[255, 0, 0, 93]),
            ("BGR", &[0, 0, 255]),
            ("RGB", &[255, 0, 0]),
        ] {
            let desc = format!(
                "appsrc name=src format=time caps=video/x-raw,format={format},width={w},height={h},framerate=0/1 \
                 ! omacamyuv ! video/x-raw,format=I420,width=8,height=4 ! appsink sync=false name=out"
            );
            let pipe = gst::parse::launch(&desc)
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap();
            let src = pipe
                .by_name("src")
                .unwrap()
                .downcast::<gst_app::AppSrc>()
                .unwrap();
            let sink = pipe
                .by_name("out")
                .unwrap()
                .downcast::<gst_app::AppSink>()
                .unwrap();
            let stride = (w * red.len()).next_multiple_of(4);
            let mut image = vec![151; stride * h];
            for row in image.chunks_exact_mut(stride) {
                row[..w * red.len()].copy_from_slice(&red.repeat(w));
            }
            let mut frame = gst::Buffer::from_mut_slice(image);
            let pts = gst::ClockTime::from_mseconds(70);
            frame.get_mut().unwrap().set_pts(pts);
            pipe.set_state(gst::State::Playing).unwrap();
            src.push_buffer(frame).unwrap();
            src.end_of_stream().unwrap();
            let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(2));
            pipe.set_state(gst::State::Null).unwrap();
            let sample = sample.unwrap();
            let caps = sample.caps().unwrap().structure(0).unwrap();
            assert_eq!(caps.get::<&str>("colorimetry").unwrap(), "bt709");
            assert_eq!(
                caps.get::<gst::Fraction>("framerate").unwrap(),
                gst::Fraction::new(0, 1)
            );
            let buffer = sample.buffer().unwrap();
            assert_eq!(buffer.pts(), Some(pts));
            let pixels = buffer.map_readable().unwrap();
            // 8x4 luma, then 4x2 U and V. Allow rounding by the resampler.
            for (plane, expected) in [
                (&pixels[..32], 63u8),
                (&pixels[32..40], 102),
                (&pixels[40..48], 240),
            ] {
                assert!(
                    plane.iter().all(|v| v.abs_diff(expected) <= 2),
                    "{format} {w}x{h} {plane:?}"
                );
            }
        }
    }
}

#[test]
fn moving_crop_matches_explicit_packed_rows() {
    init().unwrap();
    assert!(use_libyuv(Codec::X264));
    // The last two columns can contain padding bytes from the sensor.
    let desc = "appsrc name=src format=time caps=video/x-raw,format=BGRx,width=20,height=12,framerate=0/1 \
                ! omacamyuv name=crop ! video/x-raw,format=I420,width=8,height=4 ! appsink sync=false name=out";
    let pipe = gst::parse::launch(desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let src = pipe
        .by_name("src")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let sink = pipe
        .by_name("out")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    let crop = pipe.by_name("crop").unwrap();
    let mut pixels = vec![0u8; 20 * 12 * 4];
    for (i, pixel) in pixels.chunks_exact_mut(4).enumerate() {
        let col = i % 20;
        let row = i / 20;
        let code = if col >= 18 {
            255
        } else {
            (10 * col + 4 * row) as u8
        };
        pixel.copy_from_slice(&[code, code, code, 255]);
    }
    pipe.set_state(gst::State::Playing).unwrap();
    for (left, top) in [(0u32, 0u32), (10, 8), (4, 6), (0, 0)] {
        let edges = gst::Structure::builder("crop")
            .field("left", left)
            .field("right", 12 - left)
            .field("top", top)
            .field("bottom", 8 - top)
            .build();
        crop.set_property("crop", edges);
        src.push_buffer(gst::Buffer::from_mut_slice(pixels.clone()))
            .unwrap();
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(2))
            .unwrap();
        let image = sample.buffer().unwrap().map_readable().unwrap();
        for (i, &luma) in image[..32].iter().enumerate() {
            let col = left as usize + i % 8;
            let row = top as usize + i / 8;
            let rgb = pixels[4 * (row * 20 + col)] as usize;
            let reference = 16 + (219 * rgb + 127) / 255;
            assert!(
                luma.abs_diff(reference as u8) <= 1,
                "wrong luma at {col},{row}"
            );
        }
    }
    let invalid = gst::Structure::builder("crop")
        .field("left", u32::MAX)
        .field("right", 0u32)
        .field("top", 0u32)
        .field("bottom", 0u32)
        .build();
    crop.set_property("crop", invalid);
    src.push_buffer(gst::Buffer::from_mut_slice(pixels))
        .unwrap();
    src.end_of_stream().unwrap();
    let msg = pipe.bus().unwrap().timed_pop_filtered(
        gst::ClockTime::from_seconds(2),
        &[gst::MessageType::Error, gst::MessageType::Eos],
    );
    pipe.set_state(gst::State::Null).unwrap();
    assert_eq!(msg.unwrap().type_(), gst::MessageType::Error);
}
