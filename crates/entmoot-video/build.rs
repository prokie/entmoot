use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");

    if env::var_os("CARGO_FEATURE_FFMPEG_RS_SOFTWARE").is_some()
        && env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
    {
        // `ffmpeg_rs` links its own dav1d and OpenH264 (`rav1d` has the same function names). Unless
        // they are hidden, FFmpeg calls them instead of the versions it was built for. This only
        // affects the tests and examples of this crate; `entmoot-app` does the same for itself.
        println!("cargo:rustc-link-arg=-Wl,--exclude-libs,ALL");
    }

    let mut include_paths: Vec<PathBuf> = Vec::new();

    if let Ok(ffmpeg_dir) = env::var("FFMPEG_DIR") {
        let root = PathBuf::from(ffmpeg_dir);
        include_paths.push(root.join("include"));
        println!(
            "cargo:rustc-link-search=native={}",
            root.join("lib").display()
        );
        println!("cargo:rustc-link-lib=avcodec");
        println!("cargo:rustc-link-lib=avutil");
        println!("cargo:rustc-link-lib=swscale");
    } else {
        // `AV_FRAME_FLAG_KEY` requires FFmpeg 6.1+ (libavcodec 60.31, libavutil 58.29, libswscale 7.5).
        for (lib_name, min_ver) in [
            ("libavcodec", "60.31"),
            ("libavutil", "58.29"),
            ("libswscale", "7.5"),
        ] {
            let lib = pkg_config::Config::new()
                .atleast_version(min_ver)
                .probe(lib_name)
                .unwrap_or_else(|e| {
                    panic!(
                        "failed to locate {lib_name} >= {min_ver} (FFmpeg 6.1+) via pkg-config ({e}); install FFmpeg 6.1+ development headers or set FFMPEG_DIR"
                    )
                });
            include_paths.extend(lib.include_paths);
        }
    }

    let mut builder = bindgen::Builder::default()
        .header("wrapper.h")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate_comments(false)
        // Tight allowlist of ABI-stable FFmpeg functions/types/constants we use.
        .allowlist_function("avcodec_find_encoder_by_name")
        .allowlist_function("avcodec_find_decoder_by_name")
        .allowlist_function("avcodec_find_decoder")
        .allowlist_function("avcodec_alloc_context3")
        .allowlist_function("avcodec_free_context")
        .allowlist_function("avcodec_open2")
        .allowlist_function("avcodec_send_frame")
        .allowlist_function("avcodec_receive_packet")
        .allowlist_function("avcodec_send_packet")
        .allowlist_function("avcodec_receive_frame")
        .allowlist_function("avcodec_flush_buffers")
        .allowlist_function("av_frame_alloc")
        .allowlist_function("av_frame_free")
        .allowlist_function("av_frame_get_buffer")
        .allowlist_function("av_frame_make_writable")
        .allowlist_function("av_frame_unref")
        .allowlist_function("av_hwdevice_ctx_alloc")
        .allowlist_function("av_hwdevice_ctx_create")
        .allowlist_function("av_hwdevice_ctx_init")
        .allowlist_function("av_hwframe_ctx_alloc")
        .allowlist_function("av_hwframe_ctx_init")
        .allowlist_function("av_hwframe_get_buffer")
        .allowlist_function("av_hwframe_transfer_data")
        .allowlist_function("av_buffer_ref")
        .allowlist_function("av_buffer_unref")
        .allowlist_function("av_packet_alloc")
        .allowlist_function("av_packet_free")
        .allowlist_function("av_packet_unref")
        .allowlist_function("av_new_packet")
        .allowlist_function("av_opt_set")
        .allowlist_function("av_dict_set")
        .allowlist_function("av_dict_iterate")
        .allowlist_function("av_dict_free")
        .allowlist_function("av_strerror")
        .allowlist_function("av_log_set_level")
        .allowlist_function("sws_getContext")
        .allowlist_function("sws_alloc_context")
        .allowlist_function("sws_init_context")
        .allowlist_function("sws_scale")
        .allowlist_function("sws_scale_frame")
        .allowlist_function("av_opt_set_int")
        .allowlist_function("av_buffer_create")
        .allowlist_function("av_image_fill_plane_sizes")
        .allowlist_function("sws_freeContext")
        .allowlist_function("sws_getCoefficients")
        .allowlist_function("sws_setColorspaceDetails")
        .allowlist_type("AVBufferRef")
        .allowlist_type("AVCodec")
        .allowlist_type("AVCodecContext")
        .allowlist_type("AVCodecID")
        .allowlist_type("AVDictionary")
        .allowlist_type("AVDictionaryEntry")
        .allowlist_type("AVFrame")
        .allowlist_type("AVHWDeviceContext")
        .allowlist_type("AVHWDeviceType")
        .allowlist_type("AVHWFramesContext")
        .allowlist_type("AVPacket")
        .allowlist_type("AVPictureType")
        .allowlist_type("AVPixelFormat")
        .allowlist_type("AVColorSpace")
        .allowlist_type("AVColorRange")
        .allowlist_type("AVRational")
        .allowlist_type("SwsContext")
        .allowlist_var("AV_PKT_FLAG_KEY")
        .allowlist_var("AV_BUFFER_FLAG_READONLY")
        .allowlist_var("AV_FRAME_FLAG_KEY")
        .allowlist_var("AV_CODEC_FLAG_LOW_DELAY")
        .allowlist_var("FF_THREAD_SLICE")
        .allowlist_var("AV_LOG_ERROR")
        .allowlist_var("AV_LOG_QUIET")
        .allowlist_var("AV_NOPTS_VALUE")
        .allowlist_var("ENTMOOT_SWS_FAST_BILINEAR")
        .allowlist_var("SWS_CS_ITU709")
        .allowlist_var("EAGAIN")
        .allowlist_var("ENOMEM")
        .allowlist_var("EINVAL");

    for inc in include_paths {
        builder = builder.clang_arg(format!("-I{}", inc.display()));
    }

    let bindings = builder
        .generate()
        .expect("unable to generate FFmpeg bindings via bindgen");

    let out_path = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR missing"));
    bindings
        .write_to_file(out_path.join("ffmpeg_bindings.rs"))
        .expect("unable to write ffmpeg_bindings.rs");
}
