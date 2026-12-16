// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    println!("cargo:rerun-if-changed=src/yuv.c");
    #[cfg(feature = "libyuv")]
    {
        let video = pkg_config::probe_library("gstreamer-video-1.0")
            .expect("libyuv recording needs the GStreamer video headers");
        cc::Build::new()
            .file("src/yuv.c")
            .includes(video.include_paths)
            .compile("omacam_yuv");
        println!("cargo:rustc-link-lib=yuv");
    }
}
