/*
 * Personal and Educational Free License (PEF License / PEFL)
 * Version 1.0 - 2026-05-26
 * Copyright (c) 2026 Rubens Rainelli
 *
 * Contact Details:
 *   Email: rubens@rainelli.it
 *   GitHub: https://github.com/RubensRainelli/
 *   Tel: (+39) 342 811 5882
 *
 * Personal and educational free use permitted.
 * Corporate, business or enterprise use prohibited without written authorization and fee.
 * The full license can be found in the LICENSE file.
 */

#![cfg(not(target_os = "windows"))]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use smartcam_capture::{
    enumerate_camera_devices, CameraCaptureConfig, CameraDeviceInfo, CameraSource,
    VirtualCameraSink, VirtualCameraSinkConfig,
};
use smartcam_engine::{CropStrategy, SimdTier, SmartCamEngine};

use crate::config::{resolve_aspect_ratio_pair, resolve_repo_root, SmartCamConfig};
use crate::pefl_guard::check_pefl_cli;

#[cfg(target_os = "linux")]
type PlatformCamera = smartcam_capture::V4l2CameraCapture;
#[cfg(target_os = "linux")]
type PlatformSink = smartcam_capture::V4l2VirtualCameraSink;

#[cfg(target_os = "macos")]
type PlatformCamera = smartcam_capture::CmioCameraCapture;
#[cfg(target_os = "macos")]
type PlatformSink = smartcam_capture::CmioVirtualCameraSink;

/// Camera the app opens, with the Windows app's rule (`diagnostics::select_best_default_camera_index`):
/// the configured camera when it is listed and not infrared, else the first RGB camera, else the
/// first camera. With no camera listed, the configured index is kept.
fn select_camera_index(cameras: &[CameraDeviceInfo], configured: u32) -> u32 {
    if cameras
        .iter()
        .any(|c| c.index == configured && !c.is_infrared)
    {
        return configured;
    }
    cameras
        .iter()
        .find(|c| !c.is_infrared)
        .or_else(|| cameras.first())
        .map_or(configured, |c| c.index)
}

/// Aspect ratio of the crop for `framing_output.aspect_ratio` and a source frame, the same as the
/// Windows app: "native", "custom" and unknown values keep the source's own ratio.
fn crop_aspect(aspect_ratio: &str, src_w: u32, src_h: u32) -> (u32, u32) {
    resolve_aspect_ratio_pair(aspect_ratio.trim(), src_w, src_h)
}

pub fn run_linux_main() {
    let repo_root = resolve_repo_root();
    let mut cfg_path: PathBuf = repo_root.join("config").join("default_config.yaml");

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut max_frames: u64 = 0;
    let mut status_only = false;
    let mut accept_pefl = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "SmartCam v2.1.1 (100% Pure Rust — PEFL v1.0) — Copyright (c) 2026 Rubens Rainelli"
                );
                println!("Usage: SmartCam [--status] [--frames N] [--headless] [--config <path>] [--accept-pefl]");
                return;
            }
            "--status" => status_only = true,
            "--accept-pefl" => accept_pefl = true,
            "--config" if i + 1 < args.len() => {
                i += 1;
                cfg_path = PathBuf::from(&args[i]);
            }
            "--frames" if i + 1 < args.len() => {
                i += 1;
                max_frames = args[i].parse().unwrap_or(10);
            }
            _ => {}
        }
        i += 1;
    }

    if !accept_pefl && !check_pefl_cli(&repo_root) {
        std::process::exit(1);
    }

    let cfg = SmartCamConfig::load_from_file(&cfg_path);

    let engine = SmartCamEngine::new(SimdTier::Auto);
    let simd_name = engine.get_active_simd_name();
    let cameras = enumerate_camera_devices();

    println!("============================================================");
    println!("  SmartCam v2.1.1 (100% Pure Rust Engine & Native Capture)");
    println!("  SIMD Backend : {}", simd_name);
    println!("  Cameras      : {} detected", cameras.len());

    for dev in &cameras {
        println!(
            "    [{}] {} ({}) {}",
            dev.index,
            dev.friendly_name,
            dev.symbolic_link,
            if dev.is_infrared { "[IR]" } else { "[RGB]" }
        );
    }
    let selected_cam = select_camera_index(&cameras, cfg.camera_input.device_index);
    println!("============================================================");

    if status_only {
        return;
    }

    let cam_w = cfg.camera_input.width.max(640);
    let cam_h = cfg.camera_input.height.max(480);
    let out_w = cfg.framing_output.output_width.max(640);
    let out_h = cfg.framing_output.output_height.max(480);
    let fps = cfg.camera_input.fps.max(15);

    let crop_strategy = if cfg
        .framing_output
        .crop_strategy
        .eq_ignore_ascii_case("letterbox")
    {
        CropStrategy::Letterbox
    } else {
        CropStrategy::CenterCrop
    };

    let mut camera = PlatformCamera::default();
    let _ = camera.open(&CameraCaptureConfig {
        device_index: selected_cam,
        device_id: cfg.camera_input.device_id.clone(),
        width: cam_w,
        height: cam_h,
        target_fps: fps,
        bit_depth: cfg.camera_input.bit_depth,
    });

    let mut sink = PlatformSink::default();
    let _ = sink.initialize(&VirtualCameraSinkConfig {
        friendly_name: cfg.virtual_camera.friendly_name.clone(),
        shared_memory_name: cfg.virtual_camera.shared_memory_name.clone(),
        width: out_w,
        height: out_h,
        fps,
    });

    let mut raw_buf = vec![0u8; (cam_w.max(out_w) as usize) * (cam_h.max(out_h) as usize) * 4];
    let mut framed_buf = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    let mut bg_buf = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    let mut mask_buf = vec![255u8; (out_w as usize) * (out_h as usize)];
    let mut out_buf = vec![0u8; (out_w as usize) * (out_h as usize) * 4];

    let mut engine = engine;
    let interval = Duration::from_millis((1000 / fps.max(1)) as u64);
    let mut frames = 0u64;

    println!(
        "[SmartCam v2.1.1] Active Virtual Camera 'SmartCam' ({}x{} @ {} FPS). Press Ctrl+C to stop.",
        out_w, out_h, fps
    );

    loop {
        let t0 = Instant::now();
        let (rw, rh) = match camera.read_frame(&mut raw_buf) {
            Some((w, h)) if w > 0 && h > 0 => (w, h),
            _ => (out_w, out_h),
        };

        let needed_raw = (rw as usize) * (rh as usize) * 4;
        if raw_buf.len() < needed_raw {
            raw_buf.resize(needed_raw, 0);
        }

        let (aspect_w, aspect_h) = crop_aspect(&cfg.framing_output.aspect_ratio, rw, rh);

        engine.crop_scale_bgra(
            &raw_buf,
            rw,
            rh,
            rw * 4,
            &mut framed_buf,
            out_w,
            out_h,
            out_w * 4,
            aspect_w,
            aspect_h,
            crop_strategy,
        );

        if cfg
            .compositor
            .background_mode
            .eq_ignore_ascii_case("solid_color")
        {
            engine.fill_solid_bg(
                &mut bg_buf,
                out_w,
                out_h,
                out_w * 4,
                cfg.compositor.background_color_rgb[0],
                cfg.compositor.background_color_rgb[1],
                cfg.compositor.background_color_rgb[2],
                true,
            );
        } else {
            engine.generate_blurred_bg(
                &framed_buf,
                &mut bg_buf,
                out_w,
                out_h,
                out_w * 4,
                cfg.compositor.background_blur_radius.max(1),
            );
        }

        if cfg.segmentation.mode.eq_ignore_ascii_case("passthrough") {
            out_buf.copy_from_slice(&framed_buf);
        } else {
            if cfg.segmentation.mode.eq_ignore_ascii_case("green_screen") {
                engine.compute_greenscreen_mask(
                    &framed_buf,
                    out_w,
                    out_h,
                    out_w * 4,
                    &mut mask_buf,
                    out_w,
                    true,
                );
            } else {
                engine.compute_ai_mask(
                    &framed_buf,
                    out_w,
                    out_h,
                    out_w * 4,
                    &mut mask_buf,
                    out_w,
                    true,
                    cfg.ai_enabled,
                );
            }

            engine.blend_bgra(
                &framed_buf,
                &bg_buf,
                &mask_buf,
                &mut out_buf,
                out_w,
                out_h,
                out_w * 4,
                out_w * 4,
                out_w,
                out_w * 4,
            );
        }

        let _ = sink.push_frame(&out_buf, out_w, out_h, fps);

        frames += 1;
        if max_frames > 0 && frames >= max_frames {
            break;
        }
        let el = t0.elapsed();
        if el < interval {
            std::thread::sleep(interval - el);
        }
    }

    camera.close();
    sink.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cam(index: u32, is_infrared: bool) -> CameraDeviceInfo {
        CameraDeviceInfo {
            index,
            friendly_name: format!("cam{index}"),
            symbolic_link: format!("/dev/video{index}"),
            is_infrared,
        }
    }

    #[test]
    fn select_camera_index_keeps_the_configured_rgb_camera() {
        // Same rule as the Windows app (diagnostics::select_best_default_camera_index).
        let cameras = [cam(0, false), cam(1, true), cam(2, false)];
        assert_eq!(select_camera_index(&cameras, 2), 2, "configured RGB camera");
        assert_eq!(
            select_camera_index(&cameras, 1),
            0,
            "configured IR camera: first RGB"
        );
        assert_eq!(
            select_camera_index(&cameras, 7),
            0,
            "configured camera missing: first RGB"
        );
        let ir_first = [cam(0, true), cam(1, false)];
        assert_eq!(
            select_camera_index(&ir_first, 0),
            1,
            "IR sensor listed first: first RGB"
        );
        assert_eq!(
            select_camera_index(&[cam(3, true)], 0),
            3,
            "only IR cameras: the first one"
        );
        assert_eq!(
            select_camera_index(&[], 4),
            4,
            "no camera listed: keep the configured index"
        );
    }

    #[test]
    fn crop_aspect_matches_the_windows_app() {
        // The Windows app crops with config::resolve_aspect_ratio_pair.
        for ar in ["16:9", "4:3", "1:1", "9:16", "native", "custom", ""] {
            assert_eq!(
                crop_aspect(ar, 1280, 720),
                crate::config::resolve_aspect_ratio_pair(ar, 1280, 720),
                "aspect_ratio {ar:?}"
            );
        }
    }
}
