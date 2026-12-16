use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

use crate::{
    codec::{enable_vram_option, EncoderApi, EncoderCfg, Rfi},
    hwcodec::HwCodecConfig,
    AdapterDevice, CodecFormat, EncodeInput, EncodeYuvFormat, Pixfmt,
};
use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, VideoFrame};
use hbb_common::{
    anyhow::{anyhow, bail, Context},
    bytes::Bytes,
    log, ResultType,
};
pub use hwcodec::common::Driver;
use hwcodec::{
    common::{DataFormat, MAX_GOP},
    vram::{
        decode::{self, DecodeFrame, Decoder},
        encode::{self, EncodeFrame, Encoder},
        Available, DecodeContext, DynamicContext, EncodeContext, FeatureContext,
    },
};

#[cfg(test)]
mod repeat_tests;

// https://www.reddit.com/r/buildapc/comments/d2m4ny/two_graphics_cards_two_monitors/
// https://www.reddit.com/r/techsupport/comments/t2v9u6/dual_monitor_setup_with_dual_gpu/
// https://cybersided.com/two-monitors-two-gpus/
// https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device-getadapterluid#remarks
lazy_static::lazy_static! {
    static ref ENOCDE_NOT_USE: Arc<Mutex<HashMap<String, bool>>> = Default::default();
    static ref FALLBACK_GDI_DISPLAYS: Arc<Mutex<HashSet<String>>> = Default::default();
}

// Roadmap M22: UDP lanes that want reference frame invalidation now (`RfiEncoderWanted`), and
// whether the NV SDK driver failed in this process (open or encode): then FFmpeg stays.
static RFI_WANTED: AtomicUsize = AtomicUsize::new(0);
static NV_RFI_FAILED: AtomicBool = AtomicBool::new(false);
// hwcodec takes the RFI request through one process-wide flag (`set_nv_rfi`) that the NV SDK
// driver's encoder reads while it opens: displays opening encoders on their own capture
// threads must not interleave between setting it and opening.
static OPEN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Held while a UDP lane that takes recovery points is offered or live (roadmap M22, host option
/// `enable-nvenc-rfi`): HEVC encoders on NVIDIA opened meanwhile use hwcodec's NV SDK driver,
/// which has reference frame invalidation, instead of FFmpeg nvenc.
pub struct RfiEncoderWanted(());

impl RfiEncoderWanted {
    pub fn new() -> Self {
        RFI_WANTED.fetch_add(1, Ordering::Relaxed);
        Self(())
    }
}

impl Drop for RfiEncoderWanted {
    fn drop(&mut self) {
        RFI_WANTED.fetch_sub(1, Ordering::Relaxed);
    }
}

fn rfi_wanted() -> bool {
    RFI_WANTED.load(Ordering::Relaxed) > 0 && !NV_RFI_FAILED.load(Ordering::Relaxed)
}

#[derive(Debug, Clone)]
pub struct VRamEncoderConfig {
    pub device: AdapterDevice,
    pub width: usize,
    pub height: usize,
    pub quality: f32,
    pub feature: FeatureContext,
    pub keyframe_interval: Option<usize>,
    /// Host stream resolution: the input texture is larger than width x height and is scaled
    /// down by the driver's BGRA -> NV12 blit (FFmpeg or MFX only). Never with RFI.
    pub scaled: bool,
}

pub struct VRamEncoder {
    encoder: Encoder,
    pub format: DataFormat,
    ctx: EncodeContext,
    bitrate: u32,
    last_frame_len: usize,
    same_bad_len_counter: usize,
    // Opened as FFmpeg nvenc with `nvenc-vbv-frames` > 0 (`small_vbv`).
    small_vbv: bool,
    // Virtual framerate: the nominal frame rate this nvenc encoder was opened at
    // (`nvenc-nominal-fps`), 0 when off.
    nominal_fps: u32,
    // M22: opened as the NV SDK driver with reference frame invalidation (`set_nv_rfi(true)`).
    nv_rfi: bool,
    // M22: HEVC on NVIDIA opened without RFI with `enable-nvenc-rfi=Y`: a lane that wants RFI
    // reopens it (`wants_rfi_encoder`).
    rfi_upgradable: bool,
    // The last encode gave a recovery point (`take_recovery_point`).
    recovery: bool,
    // b23, NV SDK driver: the VBV in frames it runs with (0: the driver's default) and the frame
    // rate it is configured at, so every bitrate or frame rate change keeps the VBV in frames.
    nv_vbv: i32,
    nv_fps: u32,
    // b23, NV SDK driver: submit to bitstream lock of the last encode, microseconds.
    hw_encode_us: Option<u32>,
}

impl EncoderApi for VRamEncoder {
    fn new(cfg: EncoderCfg, _i444: bool) -> ResultType<Self>
    where
        Self: Sized,
    {
        match cfg {
            EncoderCfg::VRAM(config) => {
                let bitrate = Self::bitrate(
                    config.feature.data_format,
                    config.width,
                    config.height,
                    config.quality,
                );
                let gop = config.keyframe_interval.unwrap_or(MAX_GOP as _) as i32;
                // Virtual framerate, nvenc only (FFmpeg nvenc or the NVENC SDK driver): opened
                // at the nominal frame rate, the bitrate follows the running one (`set_fps`).
                // AMF and QSV keep 30.
                let nvenc = config.feature.vendor == Driver::NV
                    && matches!(config.feature.driver, Driver::FFMPEG | Driver::NV);
                let nominal_fps = if nvenc {
                    crate::codec::nvenc_nominal_fps()
                } else {
                    0
                };
                let ctx = EncodeContext {
                    f: config.feature.clone(),
                    d: DynamicContext {
                        device: Some(config.device.device),
                        width: config.width as _,
                        height: config.height as _,
                        kbitrate: bitrate as _,
                        framerate: if nominal_fps > 0 { nominal_fps as _ } else { 30 },
                        gop,
                    },
                };
                let vbv_frames = crate::codec::nvenc_vbv_frames();
                hwcodec::ffmpeg::set_nvenc_vbv_frames(vbv_frames);
                // M22: HEVC on NVIDIA with `enable-nvenc-rfi=Y`. While a lane wants RFI it opens as
                // the NV SDK driver with RFI (`set_nv_rfi`: keeps its input, HEVC RFI): FFmpeg
                // nvenc is replaced by it, an NV SDK driver encoder hwcodec picked itself gets it
                // too. Without a lane every encoder opens as upstream.
                let nv_hevc = crate::codec::enable_nvenc_rfi()
                    && config.feature.vendor == Driver::NV
                    && config.feature.data_format == DataFormat::H265;
                // A scaled input needs the FFmpeg/MFX blit: no RFI, and no reopen for it later.
                // b23: opened as the NV SDK driver from the start (no `nv_rfi` restart when a
                // lane comes), unless it failed in this process.
                // b26: the capture loop reopens it once the input is unscaled (`rfi_restorable`).
                let rfi_on =
                    nv_hevc && !NV_RFI_FAILED.load(Ordering::Relaxed) && !config.scaled;
                // b23: VBV of an NV SDK driver encoder, from its open bitrate and frame rate.
                let nv_vbv = crate::codec::nv_vbv_frames();
                let nv_fps = ctx.d.framerate.max(1) as u32;
                let open_guard = OPEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                hwcodec::vram::encode::set_nv_rfi(rfi_on);
                // b23: slices (nvenc only) and GDR waves (NV SDK driver with RFI) of this open.
                hwcodec::ffmpeg::set_nvenc_slices(crate::codec::nvenc_slices());
                let gdr_frames = crate::codec::nvenc_gdr_frames();
                hwcodec::vram::encode::set_nv_open_gdr(
                    gdr_frames,
                    crate::codec::nvenc_gdr_spspps(),
                );
                hwcodec::vram::encode::set_nv_open_rc(
                    if nv_vbv > 0 {
                        crate::codec::nv_vbv_bits(bitrate, nv_fps, nv_vbv)
                    } else {
                        0
                    },
                    nv_vbv == 1,
                    crate::codec::nvenc_multipass(),
                );
                let mut ctx = ctx;
                let mut nv_rfi = false;
                let mut opened = None;
                if rfi_on {
                    let mut nv_ctx = ctx.clone();
                    nv_ctx.f.driver = Driver::NV;
                    match Encoder::new(nv_ctx.clone()) {
                        Ok(encoder) => {
                            log::info!(
                                "vram encoder: NV SDK driver for reference frame invalidation (luid {})",
                                nv_ctx.f.luid
                            );
                            ctx = nv_ctx;
                            nv_rfi = true;
                            opened = Some(encoder);
                        }
                        Err(_) => {
                            NV_RFI_FAILED.store(true, Ordering::Relaxed);
                            hwcodec::vram::encode::set_nv_rfi(false);
                            log::warn!(
                                "vram encoder: the NV SDK driver failed to open with RFI, opened as before (no RFI in this process)"
                            );
                        }
                    }
                }
                let opened = match opened {
                    Some(encoder) => Ok(encoder),
                    None => Encoder::new(ctx.clone()),
                };
                drop(open_guard);
                let nv_driver = ctx.f.driver == Driver::NV;
                // hwcodec applies the VBV to the FFmpeg driver's nvenc (`set_vbv`) and, b23, to
                // the NV SDK driver; static refine also needs encode_last there (`nv_rfi`).
                let small_vbv = vbv_frames > 0
                    && ((ctx.f.driver == Driver::FFMPEG && ctx.f.vendor == Driver::NV)
                        || (nv_rfi && nv_vbv > 0));
                if nv_driver {
                    log::info!(
                        "vram encoder: NV SDK driver kbps={bitrate} fps={nv_fps} vbv_frames={nv_vbv} vbv_kb={} mp={} slices={} gdr_frames={}",
                        if nv_vbv > 0 {
                            crate::codec::nv_vbv_bits(bitrate, nv_fps, nv_vbv) / 8000
                        } else {
                            0
                        },
                        crate::codec::nvenc_multipass(),
                        crate::codec::nvenc_slices(),
                        if nv_rfi { gdr_frames } else { 0 }
                    );
                }
                match opened {
                    Ok(encoder) => Ok(VRamEncoder {
                        encoder,
                        ctx,
                        format: config.feature.data_format,
                        bitrate,
                        last_frame_len: 0,
                        same_bad_len_counter: 0,
                        small_vbv,
                        nominal_fps,
                        nv_rfi,
                        rfi_upgradable: nv_hevc && !nv_rfi && !config.scaled,
                        recovery: false,
                        nv_vbv: if nv_driver { nv_vbv } else { 0 },
                        nv_fps,
                        hw_encode_us: None,
                    }),
                    Err(_) => Err(anyhow!(format!("Failed to create encoder"))),
                }
            }
            _ => Err(anyhow!("encoder type mismatch")),
        }
    }

    fn encode_to_message(
        &mut self,
        frame: EncodeInput,
        ms: i64,
    ) -> ResultType<base::message_proto::VideoFrame> {
        #[cfg(all(windows, feature = "vram"))]
        let repeated = matches!(&frame, EncodeInput::Repeat);
        #[cfg(not(all(windows, feature = "vram")))]
        let repeated = false;
        let (texture, rotation) = if repeated {
            (std::ptr::null_mut(), 0)
        } else {
            frame.texture()?
        };
        if rotation != 0 {
            // to-do: support rotation
            // Both the encoder and display(w,h) information need to be changed.
            bail!("rotation not supported");
        }
        let mut vf = VideoFrame::new();
        let mut frames = Vec::new();
        let result = if repeated {
            self.encode_repeat(ms)
        } else {
            self.encode(texture, ms)
        };
        for frame in result.with_context(|| "Failed to encode")? {
            // 2: a recovery point after `invalidate_refs` (M22), sent as a P frame.
            self.recovery |= frame.key == 2;
            frames.push(EncodedVideoFrame {
                data: Bytes::from(frame.data),
                pts: frame.pts,
                key: frame.key == 1,
                gdr: self.gdr_mark(),
                ..Default::default()
            });
        }
        if repeated && frames.is_empty() {
            return Ok(vf);
        }
        if frames.len() > 0 {
            // This kind of problem is occurred after a period of time when using the AMD SDK,
            // the encoding length is fixed at about 40, and the picture is still.
            // Fork: hwcodec still has the AMF SDK driver, so the check stays; a static repeat
            // keeps the detection state as it is.
            const MIN_BAD_LEN: usize = 100;
            const MAX_BAD_COUNTER: usize = 30;
            if !repeated {
                let this_frame_len = frames[0].data.len();
                if self.ctx.f.driver == Driver::AMF
                    && this_frame_len < MIN_BAD_LEN
                    && this_frame_len == self.last_frame_len
                {
                    self.same_bad_len_counter += 1;
                    if self.same_bad_len_counter >= MAX_BAD_COUNTER {
                        log::info!(
                            "{} times encoding len is {}, switch",
                            self.same_bad_len_counter,
                            self.last_frame_len
                        );
                        bail!(crate::codec::ENCODE_NEED_SWITCH);
                    }
                } else {
                    self.same_bad_len_counter = 0;
                }
                self.last_frame_len = this_frame_len;
            }
            let frames = EncodedVideoFrames {
                frames: frames.into(),
                ..Default::default()
            };
            match self.format {
                DataFormat::H264 => vf.set_h264s(frames),
                DataFormat::H265 => vf.set_h265s(frames),
                _ => bail!("{:?} not supported", self.format),
            }
            Ok(vf)
        } else {
            Err(anyhow!("no valid frame"))
        }
    }

    fn request_keyframe(&mut self) -> bool {
        self.encoder.request_keyframe().is_ok()
    }

    fn small_vbv(&self) -> bool {
        self.small_vbv
    }

    fn virtual_fps(&self) -> bool {
        self.nominal_fps > 0
    }

    fn set_fps(&mut self, fps: u32) -> bool {
        if self.nv_vbv > 0 && self.nominal_fps > 0 && fps > 0 {
            return self.nv_set_rate(self.bitrate, fps, self.nv_vbv);
        }
        self.nominal_fps > 0 && fps > 0 && self.encoder.set_framerate(fps as _).is_ok()
    }

    fn encode_last(&mut self, ms: i64) -> ResultType<VideoFrame> {
        let mut recovery = false;
        let mut frames: Vec<_> = match self.encoder.encode_last(ms) {
            Ok(v) => v
                .drain(..)
                .map(|frame| {
                    recovery |= frame.key == 2;
                    EncodedVideoFrame {
                        data: Bytes::from(frame.data),
                        pts: frame.pts,
                        key: frame.key == 1,
                        ..Default::default()
                    }
                })
                .collect(),
            Err(code) => bail!("encode_last produced no packet, code: {code}"),
        };
        let gdr = self.gdr_mark();
        frames.iter_mut().for_each(|f| f.gdr = gdr);
        if frames.is_empty() {
            bail!("no valid frame");
        }
        self.recovery |= recovery;
        let frames = EncodedVideoFrames {
            frames: frames.into(),
            ..Default::default()
        };
        let mut vf = VideoFrame::new();
        match self.format {
            DataFormat::H264 => vf.set_h264s(frames),
            DataFormat::H265 => vf.set_h265s(frames),
            _ => bail!("{:?} not supported", self.format),
        }
        Ok(vf)
    }

    fn yuvfmt(&self) -> EncodeYuvFormat {
        // useless
        EncodeYuvFormat {
            pixfmt: Pixfmt::BGRA,
            w: self.ctx.d.width as _,
            h: self.ctx.d.height as _,
            stride: Vec::new(),
            u: 0,
            v: 0,
        }
    }

    #[cfg(feature = "vram")]
    fn input_texture(&self) -> bool {
        true
    }

    fn set_quality(&mut self, ratio: f32) -> ResultType<()> {
        let bitrate = Self::bitrate(
            self.ctx.f.data_format,
            self.ctx.d.width as _,
            self.ctx.d.height as _,
            ratio,
        );
        if bitrate > 0 {
            if self.nv_vbv > 0 {
                self.nv_set_rate(bitrate, self.nv_fps, self.nv_vbv);
            } else if self.encoder.set_bitrate((bitrate) as _).is_ok() {
                self.bitrate = bitrate;
            }
        }
        Ok(())
    }

    fn takes_kbps(&self) -> bool {
        self.ctx.f.driver == Driver::NV
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Option<ResultType<()>> {
        if !self.takes_kbps() {
            return None;
        }
        if kbps == 0 || kbps == self.bitrate {
            return Some(Ok(()));
        }
        let ok = if self.nv_vbv > 0 {
            self.nv_set_rate(kbps, self.nv_fps, self.nv_vbv)
        } else if self.encoder.set_bitrate(kbps as _).is_ok() {
            self.bitrate = kbps;
            true
        } else {
            false
        };
        Some(if ok {
            Ok(())
        } else {
            Err(anyhow!("set bitrate {kbps} kbps failed"))
        })
    }

    fn reconfigure_wan(&mut self) -> bool {
        if self.ctx.f.driver != Driver::NV {
            return false;
        }
        let nominal = crate::codec::nvenc_nominal_fps();
        let fps = if nominal > 0 { nominal } else { 30 };
        let frames = crate::codec::nv_vbv_frames();
        let vbv = if frames > 0 {
            crate::codec::nv_vbv_bits(self.bitrate, fps, frames)
        } else {
            0
        };
        if self
            .encoder
            .nv_set_rate(self.bitrate as _, fps as _, vbv, frames == 1)
            .is_err()
        {
            return false;
        }
        log::info!(
            "vram encoder: NV SDK driver reconfigured for the internet encoder profile: kbps={} fps={fps} vbv_frames={frames} vbv_kb={}",
            self.bitrate,
            vbv / 8000
        );
        self.nominal_fps = nominal;
        self.nv_fps = fps;
        self.nv_vbv = frames;
        self.small_vbv = self.nv_rfi && frames > 0 && crate::codec::nvenc_vbv_frames() > 0;
        true
    }

    fn take_hw_encode_us(&mut self) -> Option<u32> {
        self.hw_encode_us.take()
    }

    fn last_qp(&self) -> Option<u32> {
        self.encoder.last_qp()
    }

    fn request_wave(&mut self) -> bool {
        self.nv_rfi && self.encoder.request_intra_refresh(0).is_ok()
    }

    fn bitrate(&self) -> u32 {
        self.bitrate
    }

    fn support_changing_quality(&self) -> bool {
        true
    }

    fn latency_free(&self) -> bool {
        true
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn disable(&self) {
        if self.nv_rfi {
            // The NV SDK driver with RFI failed: opened as before (FFmpeg nvenc or the NV SDK
            // driver without RFI) for this process, hardware stays.
            NV_RFI_FAILED.store(true, Ordering::Relaxed);
            log::warn!("vram encoder: the NV SDK driver with RFI failed, no RFI from the next start");
            return;
        }
        HwCodecConfig::clear(true, true);
    }

    fn invalidate_refs(&mut self, from_pts: i64) -> Rfi {
        if !self.nv_rfi {
            return Rfi::Unsupported;
        }
        match self.encoder.invalidate_refs(from_pts) {
            Ok(()) => Rfi::Done,
            Err(-1) => Rfi::Unsupported,
            Err(_) => Rfi::TooLate,
        }
    }

    fn take_recovery_point(&mut self) -> bool {
        std::mem::take(&mut self.recovery)
    }

    fn wants_rfi_encoder(&self) -> bool {
        self.rfi_upgradable && rfi_wanted()
    }

    fn scales_input_texture(&self) -> bool {
        Self::scales_input(&self.ctx.f)
    }
}

impl VRamEncoder {
    /// Host stream resolution: encoders of this driver take an input texture larger than their
    /// size and scale it down (hwcodec's FFmpeg and MFX drivers, a hwcodec that has it).
    pub fn scales_input(feature: &FeatureContext) -> bool {
        matches!(feature.driver, Driver::FFMPEG | Driver::MFX) && encode::supports_scaled_input()
    }

    /// Some texture encoder of this host could scale its input (login size prediction).
    pub fn scaled_input_possible() -> bool {
        encode::supports_scaled_input()
            && HwCodecConfig::get()
                .vram_encode
                .iter()
                .any(|f| matches!(f.driver, Driver::FFMPEG | Driver::MFX))
    }

    /// An encoder of `feature` opened now would be the NV SDK driver with reference frame
    /// invalidation (M22; b23: opened so from the start), unless it is scaled.
    pub fn rfi_would_open(feature: &FeatureContext) -> bool {
        crate::codec::enable_nvenc_rfi()
            && feature.vendor == Driver::NV
            && feature.data_format == DataFormat::H265
            && !NV_RFI_FAILED.load(Ordering::Relaxed)
    }

    /// b26: an encoder of `cfg` opened for a scaled input, so without RFI, would open with RFI
    /// for an unscaled one, and a UDP lane wants RFI now.
    pub fn rfi_restorable(cfg: &VRamEncoderConfig) -> bool {
        cfg.scaled && Self::rfi_would_open(&cfg.feature) && rfi_wanted()
    }

    pub fn try_get(device: &AdapterDevice, format: CodecFormat) -> Option<FeatureContext> {
        let v: Vec<_> = Self::available(format)
            .drain(..)
            .filter(|e| e.luid == device.luid)
            .collect();
        if v.len() > 0 {
            // prefer ffmpeg
            if let Some(ctx) = v.iter().find(|c| c.driver == Driver::FFMPEG) {
                return Some(ctx.clone());
            }
            Some(v[0].clone())
        } else {
            None
        }
    }

    pub fn available(format: CodecFormat) -> Vec<FeatureContext> {
        let fallbacks = FALLBACK_GDI_DISPLAYS.lock().unwrap().clone();
        if !fallbacks.is_empty() {
            log::info!("fallback gdi displays not empty: {fallbacks:?}");
            return vec![];
        }
        let not_use = ENOCDE_NOT_USE.lock().unwrap().clone();
        if not_use.values().any(|not_use| *not_use) {
            log::info!("currently not use vram encoders: {not_use:?}");
            return vec![];
        }
        let data_format = match format {
            CodecFormat::H264 => DataFormat::H264,
            CodecFormat::H265 => DataFormat::H265,
            _ => return vec![],
        };
        let v: Vec<_> = crate::hwcodec::HwCodecConfig::get()
            .vram_encode
            .drain(..)
            .filter(|c| c.data_format == data_format)
            .collect();
        if crate::hwcodec::HwRamEncoder::try_get(format).is_some() {
            // has fallback, no need to require all adapters support
            v
        } else {
            let Ok(displays) = crate::Display::all() else {
                log::error!("failed to get displays");
                return vec![];
            };
            if displays.is_empty() {
                log::error!("no display found");
                return vec![];
            }
            let luids = displays
                .iter()
                .map(|d| d.adapter_luid())
                .collect::<Vec<_>>();
            if luids
                .iter()
                .all(|luid| v.iter().any(|f| Some(f.luid) == *luid))
            {
                v
            } else {
                log::info!("not all adapters support {data_format:?}, luids = {luids:?}");
                vec![]
            }
        }
    }

    // b23 GDR: `EncodedVideoFrame::gdr` of the last encode (1 wave start, 2 clean frame).
    fn gdr_mark(&self) -> u32 {
        self.encoder.last_gdr().clamp(0, 2) as u32
    }

    // b23, NV SDK driver with a VBV: bitrate, frame rate and the VBV in frames in one reconfigure.
    fn nv_set_rate(&mut self, kbps: u32, fps: u32, frames: i32) -> bool {
        let vbv = crate::codec::nv_vbv_bits(kbps, fps, frames);
        if self
            .encoder
            .nv_set_rate(kbps as _, fps as _, vbv, frames == 1)
            .is_err()
        {
            return false;
        }
        self.bitrate = kbps;
        self.nv_fps = fps;
        true
    }

    // Upstream returns a `Drain` here; the fork keeps an owned Vec: the caller's loop also
    // updates `recovery` and reads `gdr_mark()`, which a borrow of the encoder would forbid.
    pub fn encode(&mut self, texture: *mut c_void, ms: i64) -> ResultType<Vec<EncodeFrame>> {
        let nv_started = (self.ctx.f.driver == Driver::NV).then(std::time::Instant::now);
        let result = self.encoder.encode(texture, ms);
        if let Some(t) = nv_started {
            self.hw_encode_us = Some(t.elapsed().as_micros().min(u32::MAX as u128) as u32);
        }
        match result {
            Ok(v) => Ok(v.drain(..).collect()),
            Err(code) => Err(anyhow!("VRAM encode failed: {}", code)),
        }
    }

    // Upstream's static refresh (`EncodeInput::Repeat`): the last input encoded again. Upstream
    // hwcodec calls it `encode_repeat`; the fork's hwcodec has the same entry point as
    // `encode_last` (FFmpeg driver, and the NV SDK driver opened with RFI; AMF/MFX and the NV
    // SDK driver without RFI return an error, which the static refresh tolerates).
    fn encode_repeat(&mut self, ms: i64) -> ResultType<Vec<EncodeFrame>> {
        let nv_started = (self.ctx.f.driver == Driver::NV).then(std::time::Instant::now);
        let result = self.encoder.encode_last(ms);
        if let Some(t) = nv_started {
            self.hw_encode_us = Some(t.elapsed().as_micros().min(u32::MAX as u128) as u32);
        }
        match result {
            Ok(v) => Ok(v.drain(..).collect()),
            Err(code) => Err(anyhow!("VRAM repeat encode failed: {}", code)),
        }
    }

    pub fn bitrate(fmt: DataFormat, width: usize, height: usize, ratio: f32) -> u32 {
        crate::hwcodec::HwRamEncoder::calc_bitrate(width, height, ratio, fmt == DataFormat::H264)
    }

    pub fn set_not_use(video_service_name: String, not_use: bool) {
        log::info!("set {video_service_name} not use vram encode to {not_use}");
        ENOCDE_NOT_USE
            .lock()
            .unwrap()
            .insert(video_service_name, not_use);
    }

    /// Whether this display is marked as captured through GDI (no texture encoder for anyone).
    pub fn is_fallback_gdi(video_service_name: &str) -> bool {
        FALLBACK_GDI_DISPLAYS
            .lock()
            .unwrap()
            .contains(video_service_name)
    }

    pub fn set_fallback_gdi(video_service_name: String, fallback: bool) {
        if fallback {
            FALLBACK_GDI_DISPLAYS
                .lock()
                .unwrap()
                .insert(video_service_name);
        } else {
            FALLBACK_GDI_DISPLAYS
                .lock()
                .unwrap()
                .remove(&video_service_name);
        }
    }
}

pub struct VRamDecoder {
    decoder: Decoder,
}

impl VRamDecoder {
    pub fn try_get(format: CodecFormat, luid: Option<i64>) -> Option<DecodeContext> {
        let v: Vec<_> = Self::available(format, luid);
        if v.len() > 0 {
            // prefer ffmpeg
            if let Some(ctx) = v.iter().find(|c| c.driver == Driver::FFMPEG) {
                return Some(ctx.clone());
            }
            Some(v[0].clone())
        } else {
            None
        }
    }

    pub fn available(format: CodecFormat, luid: Option<i64>) -> Vec<DecodeContext> {
        let luid = luid.unwrap_or_default();
        let data_format = match format {
            CodecFormat::H264 => DataFormat::H264,
            CodecFormat::H265 => DataFormat::H265,
            _ => return vec![],
        };
        crate::hwcodec::HwCodecConfig::get()
            .vram_decode
            .drain(..)
            .filter(|c| c.data_format == data_format && c.luid == luid && luid != 0)
            .collect()
    }

    pub fn possible_available_without_check() -> (bool, bool) {
        if !enable_vram_option(false) {
            return (false, false);
        }
        let v = crate::hwcodec::HwCodecConfig::get().vram_decode;
        (
            v.iter().any(|d| d.data_format == DataFormat::H264),
            v.iter().any(|d| d.data_format == DataFormat::H265),
        )
    }

    pub fn new(format: CodecFormat, luid: Option<i64>) -> ResultType<Self> {
        let ctx = Self::try_get(format, luid).ok_or(anyhow!("Failed to get decode context"))?;
        log::info!("try create vram decoder: {ctx:?}");
        match Decoder::new(ctx) {
            Ok(decoder) => Ok(Self { decoder }),
            Err(_) => {
                HwCodecConfig::clear(true, false);
                Err(anyhow!(format!(
                    "Failed to create decoder, format: {:?}",
                    format
                )))
            }
        }
    }

    /// The hwcodec driver (FFMPEG/AMF/MFX/NV) the decoder was created with.
    pub fn driver(&self) -> String {
        format!("{:?}", self.decoder.ctx.driver)
    }

    pub fn decode<'a>(&'a mut self, data: &[u8]) -> ResultType<Vec<VRamDecoderImage<'a>>> {
        match self.decoder.decode(data) {
            Ok(v) => Ok(v.iter().map(|f| VRamDecoderImage { frame: f }).collect()),
            Err(e) => Err(anyhow!(e)),
        }
    }

    /// `decode` that, with `output == false`, skips the NV12 -> BGRA conversion and the texture
    /// hand-off on the FFMPEG driver: `Ok(None)` then means a picture was decoded without
    /// output. AMF/MFX ignore the flag and always output (`Ok(Some(images))`).
    pub fn decode_with_output<'a>(
        &'a mut self,
        data: &[u8],
        output: bool,
    ) -> ResultType<Option<Vec<VRamDecoderImage<'a>>>> {
        match self.decoder.decode_with_output(data, output) {
            Ok(Some(v)) => Ok(Some(
                v.iter().map(|f| VRamDecoderImage { frame: f }).collect(),
            )),
            Ok(None) => Ok(None),
            Err(e) => Err(anyhow!(e)),
        }
    }
}

pub struct VRamDecoderImage<'a> {
    pub frame: &'a DecodeFrame,
}

impl VRamDecoderImage<'_> {}

pub(crate) fn check_available_vram() -> (Vec<FeatureContext>, Vec<DecodeContext>, String) {
    let d = DynamicContext {
        device: None,
        width: 1280,
        height: 720,
        kbitrate: 5000,
        framerate: 60,
        gop: MAX_GOP as _,
    };
    let encoders = encode::available(d);
    let decoders = decode::available();
    let available = Available {
        e: encoders.clone(),
        d: decoders.clone(),
    };
    (
        encoders,
        decoders,
        available.serialize().unwrap_or_default(),
    )
}
