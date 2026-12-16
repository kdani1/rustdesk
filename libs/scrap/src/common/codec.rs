use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex},
    time::Instant,
};

#[cfg(feature = "hwcodec")]
use crate::hwcodec::*;
#[cfg(feature = "mediacodec")]
use crate::mediacodec::{MediaCodecDecoder, H264_DECODER_SUPPORT, H265_DECODER_SUPPORT};
#[cfg(feature = "vram")]
use crate::vram::*;
use crate::{
    aom::{self, AomDecoder, AomEncoder, AomEncoderConfig},
    common::GoogleImage,
    vpxcodec::{self, VpxDecoder, VpxDecoderConfig, VpxEncoder, VpxEncoderConfig, VpxVideoCodecId},
    CodecFormat, EncodeInput, EncodeYuvFormat, ImageRgb, ImageTexture,
};

use base::message_proto::{
    supported_decoding::PreferCodec, video_frame, Chroma, CodecAbility, EncodedVideoFrames,
    SupportedDecoding, SupportedEncoding, VideoFrame,
};
#[cfg(any(
    feature = "hwcodec",
    feature = "mediacodec",
    feature = "vram",
    target_os = "windows"
))]
use hbb_common::config::option2bool;
use hbb_common::{
    anyhow::anyhow,
    bail,
    config::{Config, PeerConfig},
    lazy_static, log,
    sysinfo::System,
    ResultType,
};

lazy_static::lazy_static! {
    static ref PEER_DECODINGS: Arc<Mutex<HashMap<i32, SupportedDecoding>>> = Default::default();
    static ref ENCODE_CODEC_FORMAT: Arc<Mutex<CodecFormat>> = Arc::new(Mutex::new(CodecFormat::VP9));
    static ref THREAD_LOG_TIME: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    static ref USABLE_ENCODING: Arc<Mutex<Option<SupportedEncoding>>> = Arc::new(Mutex::new(None));
}

pub const ENCODE_NEED_SWITCH: &'static str = "ENCODE_NEED_SWITCH";

#[derive(Debug, Clone)]
pub enum EncoderCfg {
    VPX(VpxEncoderConfig),
    AOM(AomEncoderConfig),
    #[cfg(feature = "hwcodec")]
    HWRAM(HwRamEncoderConfig),
    #[cfg(feature = "vram")]
    VRAM(VRamEncoderConfig),
}

pub trait EncoderApi {
    fn new(cfg: EncoderCfg, i444: bool) -> ResultType<Self>
    where
        Self: Sized;

    fn encode_to_message(&mut self, frame: EncodeInput, ms: i64) -> ResultType<VideoFrame>;

    fn yuvfmt(&self) -> EncodeYuvFormat;

    #[cfg(feature = "vram")]
    fn input_texture(&self) -> bool;

    fn set_quality(&mut self, ratio: f32) -> ResultType<()>;

    fn bitrate(&self) -> u32;

    fn support_changing_quality(&self) -> bool;

    fn latency_free(&self) -> bool;

    fn is_hardware(&self) -> bool;

    fn disable(&self);

    /// The next encode produces a key frame (an IDR for H.264/H.265), without restarting the
    /// encoder. False: not supported, the caller has to restart the encoder instead.
    fn request_keyframe(&mut self) -> bool {
        false
    }

    /// Encodes the last input again without a new capture (VRAM: the kept NV12 surface), with
    /// a pending `request_keyframe` applied. Encoders with YUV input do not implement it: their
    /// caller keeps the YUV buffer and passes it to `encode_to_message` again.
    fn encode_last(&mut self, _ms: i64) -> ResultType<VideoFrame> {
        bail!("encode_last not supported")
    }

    /// This encoder was opened with a VBV smaller than FFmpeg's default (FFmpeg nvenc with
    /// `nvenc-vbv-frames` > 0, roadmap M14). Static refine only runs on such an encoder.
    fn small_vbv(&self) -> bool {
        false
    }

    /// Virtual framerate (roadmap M7, option `nvenc-nominal-fps` > 0): this nvenc encoder was
    /// opened at that nominal frame rate and `set_fps` rescales its bitrate to the frame rate the
    /// loop runs at. False for every other encoder and with the option at 0.
    fn virtual_fps(&self) -> bool {
        false
    }

    /// Virtual framerate: the loop runs at `fps` from now on. FFmpeg nvenc rescales its bitrate
    /// to bitrate × clamp(nominal / fps, 0.5, 4), so its per-frame budget is bitrate / fps, with
    /// the IDR-free reconfigure of patch 0009; the NVENC SDK driver reconfigures its frame rate.
    /// No restart. False: not applied (no virtual framerate, or the encoder refused it).
    fn set_fps(&mut self, _fps: u32) -> bool {
        false
    }
    /// Reference frame invalidation (roadmap M22): from now on the encoder references no frame
    /// it encoded with a pts of `from_pts` or later, and its next frame is a recovery point
    /// (`take_recovery_point`).
    fn invalidate_refs(&mut self, _from_pts: i64) -> Rfi {
        Rfi::Unsupported
    }

    /// The frames of the last encode included a recovery point after `invalidate_refs`; reading
    /// it clears it.
    fn take_recovery_point(&mut self) -> bool {
        false
    }

    /// M22: this encoder could be replaced by one with reference frame invalidation, and a UDP
    /// lane wants that now: the capture loop restarts to switch (once; a failing switch is
    /// remembered).
    fn wants_rfi_encoder(&self) -> bool {
        false
    }

    /// Host stream resolution: this encoder takes an input texture larger than its size and
    /// scales it down (VRAM on hwcodec's FFmpeg or MFX driver). False for every other encoder.
    fn scales_input_texture(&self) -> bool {
        false
    }

    /// b23: this encoder takes its bitrate in kbps (`set_bitrate_kbps`) from the curve QoS
    /// installed at open, not as a ratio of its own size (VRAM on hwcodec's NV SDK driver).
    fn takes_kbps(&self) -> bool {
        false
    }

    /// b23: sets the configured bitrate in kbps. None: not supported (`set_quality` instead).
    fn set_bitrate_kbps(&mut self, _kbps: u32) -> Option<ResultType<()>> {
        None
    }

    /// b23: an internet viewer joined or left (`wan-encoder-profile`): applies the profile's
    /// frame rate and VBV by reconfiguring, without a restart. False: not possible here (the
    /// caller restarts the encoder as before).
    fn reconfigure_wan(&mut self) -> bool {
        false
    }

    /// b23: time the hardware encoder took for the last frame, submit to bitstream lock (NV
    /// SDK driver), microseconds; reading it clears it.
    fn take_hw_encode_us(&mut self) -> Option<u32> {
        None
    }

    /// b23: the average QP of the last encoded frame (NV SDK driver, FFmpeg nvenc), for the
    /// resolution ladder. None where the encoder does not report it.
    fn last_qp(&self) -> Option<u32> {
        None
    }

    /// b23 GDR: an intra-refresh wave starts with the next encode (NV SDK driver opened with
    /// `enable-nvenc-gdr=Y` on a GPU with HEVC intra refresh). False: not possible here, the
    /// caller forces a key frame instead.
    fn request_wave(&mut self) -> bool {
        false
    }
}

/// Result of `EncoderApi::invalidate_refs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rfi {
    /// Invalidated: the next encoded frame is a recovery point.
    Done,
    /// This encoder has no reference frame invalidation.
    Unsupported,
    /// Not possible now (the frame is unknown or too far back for the DPB): force a key frame.
    TooLate,
}

pub struct Encoder {
    pub codec: Box<dyn EncoderApi>,
}

impl Deref for Encoder {
    type Target = Box<dyn EncoderApi>;

    fn deref(&self) -> &Self::Target {
        &self.codec
    }
}

impl DerefMut for Encoder {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.codec
    }
}

pub struct Decoder {
    vp8: Option<VpxDecoder>,
    vp9: Option<VpxDecoder>,
    av1: Option<AomDecoder>,
    #[cfg(feature = "hwcodec")]
    h264_ram: Option<HwRamDecoder>,
    #[cfg(feature = "hwcodec")]
    h265_ram: Option<HwRamDecoder>,
    #[cfg(feature = "vram")]
    h264_vram: Option<VRamDecoder>,
    #[cfg(feature = "vram")]
    h265_vram: Option<VRamDecoder>,
    #[cfg(feature = "mediacodec")]
    h264_media_codec: MediaCodecDecoder,
    #[cfg(feature = "mediacodec")]
    h265_media_codec: MediaCodecDecoder,
    format: CodecFormat,
    valid: bool,
    #[cfg(feature = "hwcodec")]
    i420: Vec<u8>,
}

/// What `Decoder::handle_video_frame` produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeOutput {
    /// A picture was decoded and written to the output (`rgb`, or `texture` on the GPU path).
    Output,
    /// A picture was decoded but, as the caller asked, not converted or handed out: the output
    /// still holds the previous picture. A success, like `Output`.
    DecodedNoOutput,
    /// No picture: the packets produced none, or converting it failed. A failure, as `false`
    /// was before.
    NoFrame,
}

impl DecodeOutput {
    /// Whether a picture was decoded (with or without output).
    pub fn decoded(self) -> bool {
        self != DecodeOutput::NoFrame
    }
}

#[derive(Debug, Clone)]
pub enum EncodingUpdate {
    Update(i32, SupportedDecoding),
    Remove(i32),
    NewOnlyVP9(i32),
    Check,
}

impl Encoder {
    pub fn new(config: EncoderCfg, i444: bool) -> ResultType<Encoder> {
        log::info!("new encoder: {config:?}, i444: {i444}");
        match config {
            EncoderCfg::VPX(_) => Ok(Encoder {
                codec: Box::new(VpxEncoder::new(config, i444)?),
            }),
            EncoderCfg::AOM(_) => Ok(Encoder {
                codec: Box::new(AomEncoder::new(config, i444)?),
            }),

            #[cfg(feature = "hwcodec")]
            EncoderCfg::HWRAM(_) => match HwRamEncoder::new(config, i444) {
                Ok(hw) => Ok(Encoder {
                    codec: Box::new(hw),
                }),
                Err(e) => {
                    log::error!("new hw encoder failed: {e:?}, clear config");
                    HwCodecConfig::clear(false, true);
                    *ENCODE_CODEC_FORMAT.lock().unwrap() = CodecFormat::VP9;
                    Err(e)
                }
            },
            #[cfg(feature = "vram")]
            EncoderCfg::VRAM(_) => match VRamEncoder::new(config, i444) {
                Ok(tex) => Ok(Encoder {
                    codec: Box::new(tex),
                }),
                Err(e) => {
                    log::error!("new vram encoder failed: {e:?}, clear config");
                    HwCodecConfig::clear(true, true);
                    *ENCODE_CODEC_FORMAT.lock().unwrap() = CodecFormat::VP9;
                    Err(e)
                }
            },
        }
    }

    pub fn update(update: EncodingUpdate) {
        log::info!("update:{:?}", update);
        let mut decodings = PEER_DECODINGS.lock().unwrap();
        match update {
            EncodingUpdate::Update(id, decoding) => {
                decodings.insert(id, decoding);
            }
            EncodingUpdate::Remove(id) => {
                decodings.remove(&id);
            }
            EncodingUpdate::NewOnlyVP9(id) => {
                decodings.insert(
                    id,
                    SupportedDecoding {
                        ability_vp9: 1,
                        ..Default::default()
                    },
                );
            }
            EncodingUpdate::Check => {}
        }

        let vp8_useable = decodings.len() > 0 && decodings.iter().all(|(_, s)| s.ability_vp8 > 0);
        let av1_useable = decodings.len() > 0
            && decodings.iter().all(|(_, s)| s.ability_av1 > 0)
            && !disable_av1();
        let _all_support_h264_decoding =
            decodings.len() > 0 && decodings.iter().all(|(_, s)| s.ability_h264 > 0);
        let _all_support_h265_decoding =
            decodings.len() > 0 && decodings.iter().all(|(_, s)| s.ability_h265 > 0);
        #[allow(unused_mut)]
        let mut h264vram_encoding = false;
        #[allow(unused_mut)]
        let mut h265vram_encoding = false;
        #[cfg(feature = "vram")]
        if enable_vram_option(true) {
            if _all_support_h264_decoding {
                if VRamEncoder::available(CodecFormat::H264).len() > 0 {
                    h264vram_encoding = true;
                }
            }
            if _all_support_h265_decoding {
                if VRamEncoder::available(CodecFormat::H265).len() > 0 {
                    h265vram_encoding = true;
                }
            }
        }
        #[allow(unused_mut)]
        let mut h264hw_encoding: Option<String> = None;
        #[allow(unused_mut)]
        let mut h265hw_encoding: Option<String> = None;
        #[cfg(feature = "hwcodec")]
        if enable_hwcodec_option() {
            if _all_support_h264_decoding {
                h264hw_encoding =
                    HwRamEncoder::try_get(CodecFormat::H264).map_or(None, |c| Some(c.name));
            }
            if _all_support_h265_decoding {
                h265hw_encoding =
                    HwRamEncoder::try_get(CodecFormat::H265).map_or(None, |c| Some(c.name));
            }
        }
        let h264_useable =
            _all_support_h264_decoding && (h264vram_encoding || h264hw_encoding.is_some());
        let h265_useable =
            _all_support_h265_decoding && (h265vram_encoding || h265hw_encoding.is_some());
        let mut format = ENCODE_CODEC_FORMAT.lock().unwrap();
        let preferences: Vec<_> = decodings
            .iter()
            .filter(|(_, s)| {
                s.prefer == PreferCodec::VP9.into()
                    || s.prefer == PreferCodec::VP8.into() && vp8_useable
                    || s.prefer == PreferCodec::AV1.into() && av1_useable
                    || s.prefer == PreferCodec::H264.into() && h264_useable
                    || s.prefer == PreferCodec::H265.into() && h265_useable
            })
            .map(|(_, s)| s.prefer)
            .collect();
        *USABLE_ENCODING.lock().unwrap() = Some(SupportedEncoding {
            vp8: vp8_useable,
            av1: av1_useable,
            h264: h264_useable,
            h265: h265_useable,
            ..Default::default()
        });
        // find the most frequent preference
        let mut counts = Vec::new();
        for pref in &preferences {
            match counts.iter_mut().find(|(p, _)| p == pref) {
                Some((_, count)) => *count += 1,
                None => counts.push((pref.clone(), 1)),
            }
        }
        let max_count = counts.iter().map(|(_, count)| *count).max().unwrap_or(0);
        let (most_frequent, _) = counts
            .into_iter()
            .find(|(_, count)| *count == max_count)
            .unwrap_or((PreferCodec::Auto.into(), 0));
        let preference = most_frequent.enum_value_or(PreferCodec::Auto);

        // auto: h265 > h264 > av1/vp9/vp8
        let av1_test = Config::get_option(base::config::keys::OPTION_AV1_TEST) != "N";
        let mut auto_codec = if av1_useable && av1_test {
            CodecFormat::AV1
        } else {
            CodecFormat::VP9
        };
        if h264_useable {
            auto_codec = CodecFormat::H264;
        }
        if h265_useable {
            auto_codec = CodecFormat::H265;
        }
        if auto_codec == CodecFormat::VP9 || auto_codec == CodecFormat::AV1 {
            let mut system = System::new();
            system.refresh_memory();
            if vp8_useable && system.total_memory() <= 4 * 1024 * 1024 * 1024 {
                // 4 Gb
                auto_codec = CodecFormat::VP8
            }
        }

        *format = match preference {
            PreferCodec::VP8 => CodecFormat::VP8,
            PreferCodec::VP9 => CodecFormat::VP9,
            PreferCodec::AV1 => CodecFormat::AV1,
            PreferCodec::H264 => {
                if h264vram_encoding || h264hw_encoding.is_some() {
                    CodecFormat::H264
                } else {
                    auto_codec
                }
            }
            PreferCodec::H265 => {
                if h265vram_encoding || h265hw_encoding.is_some() {
                    CodecFormat::H265
                } else {
                    auto_codec
                }
            }
            PreferCodec::Auto => auto_codec,
        };
        if decodings.len() > 0 {
            log::info!(
                "usable: vp8={vp8_useable}, av1={av1_useable}, h264={h264_useable}, h265={h265_useable}",
            );
            log::info!(
                "connection count: {}, used preference: {:?}, encoder: {:?}",
                decodings.len(),
                preference,
                *format
            )
        }
    }

    #[inline]
    pub fn negotiated_codec() -> CodecFormat {
        ENCODE_CODEC_FORMAT.lock().unwrap().clone()
    }

    pub fn supported_encoding() -> SupportedEncoding {
        #[allow(unused_mut)]
        let mut encoding = SupportedEncoding {
            vp8: true,
            av1: !disable_av1(),
            i444: Some(CodecAbility {
                vp9: true,
                av1: true,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        #[cfg(feature = "hwcodec")]
        if enable_hwcodec_option() {
            encoding.h264 |= HwRamEncoder::try_get(CodecFormat::H264).is_some();
            encoding.h265 |= HwRamEncoder::try_get(CodecFormat::H265).is_some();
        }
        #[cfg(feature = "vram")]
        if enable_vram_option(true) {
            encoding.h264 |= VRamEncoder::available(CodecFormat::H264).len() > 0;
            encoding.h265 |= VRamEncoder::available(CodecFormat::H265).len() > 0;
        }
        encoding
    }

    pub fn usable_encoding() -> Option<SupportedEncoding> {
        USABLE_ENCODING.lock().unwrap().clone()
    }

    pub fn set_fallback(config: &EncoderCfg) {
        let format = match config {
            EncoderCfg::VPX(vpx) => match vpx.codec {
                VpxVideoCodecId::VP8 => CodecFormat::VP8,
                VpxVideoCodecId::VP9 => CodecFormat::VP9,
            },
            EncoderCfg::AOM(_) => CodecFormat::AV1,
            #[cfg(feature = "hwcodec")]
            EncoderCfg::HWRAM(hw) => {
                let name = hw.name.to_lowercase();
                if name.contains("vp8") {
                    CodecFormat::VP8
                } else if name.contains("vp9") {
                    CodecFormat::VP9
                } else if name.contains("av1") {
                    CodecFormat::AV1
                } else if name.contains("h264") {
                    CodecFormat::H264
                } else {
                    CodecFormat::H265
                }
            }
            #[cfg(feature = "vram")]
            EncoderCfg::VRAM(vram) => match vram.feature.data_format {
                hwcodec::common::DataFormat::H264 => CodecFormat::H264,
                hwcodec::common::DataFormat::H265 => CodecFormat::H265,
                _ => {
                    log::error!(
                        "should not reach here, vram not support {:?}",
                        vram.feature.data_format
                    );
                    return;
                }
            },
        };
        let current = ENCODE_CODEC_FORMAT.lock().unwrap().clone();
        if current != format {
            log::info!("codec fallback: {:?} -> {:?}", current, format);
            *ENCODE_CODEC_FORMAT.lock().unwrap() = format;
        }
    }

    pub fn use_i444(config: &EncoderCfg) -> bool {
        let decodings = PEER_DECODINGS.lock().unwrap().clone();
        let prefer_i444 = decodings
            .iter()
            .all(|d| d.1.prefer_chroma == Chroma::I444.into());
        let i444_useable = match config {
            EncoderCfg::VPX(vpx) => match vpx.codec {
                VpxVideoCodecId::VP8 => false,
                VpxVideoCodecId::VP9 => decodings.iter().all(|d| d.1.i444.vp9),
            },
            EncoderCfg::AOM(_) => decodings.iter().all(|d| d.1.i444.av1),
            #[cfg(feature = "hwcodec")]
            EncoderCfg::HWRAM(_) => false,
            #[cfg(feature = "vram")]
            EncoderCfg::VRAM(_) => false,
        };
        prefer_i444 && i444_useable && !decodings.is_empty()
    }
}

impl Decoder {
    pub fn supported_decodings(
        id_for_perfer: Option<&str>,
        _use_texture_render: bool,
        _luid: Option<i64>,
        mark_unsupported: &Vec<CodecFormat>,
    ) -> SupportedDecoding {
        let (prefer, prefer_chroma) = Self::preference(id_for_perfer);

        #[allow(unused_mut)]
        let mut decoding = SupportedDecoding {
            ability_vp8: 1,
            ability_vp9: 1,
            ability_av1: if disable_av1() { 0 } else { 1 },
            i444: Some(CodecAbility {
                vp9: true,
                av1: true,
                ..Default::default()
            })
            .into(),
            prefer: prefer.into(),
            prefer_chroma: prefer_chroma.into(),
            ..Default::default()
        };
        #[cfg(feature = "hwcodec")]
        {
            decoding.ability_h264 |= if HwRamDecoder::try_get(CodecFormat::H264).is_some() {
                1
            } else {
                0
            };
            decoding.ability_h265 |= if HwRamDecoder::try_get(CodecFormat::H265).is_some() {
                1
            } else {
                0
            };
        }
        #[cfg(feature = "vram")]
        if enable_vram_option(false) && _use_texture_render {
            decoding.ability_h264 |= if VRamDecoder::available(CodecFormat::H264, _luid).len() > 0 {
                1
            } else {
                0
            };
            decoding.ability_h265 |= if VRamDecoder::available(CodecFormat::H265, _luid).len() > 0 {
                1
            } else {
                0
            };
        }
        #[cfg(feature = "mediacodec")]
        if enable_hwcodec_option() {
            decoding.ability_h264 =
                if H264_DECODER_SUPPORT.load(std::sync::atomic::Ordering::SeqCst) {
                    1
                } else {
                    0
                };
            decoding.ability_h265 =
                if H265_DECODER_SUPPORT.load(std::sync::atomic::Ordering::SeqCst) {
                    1
                } else {
                    0
                };
        }
        for unsupported in mark_unsupported {
            match unsupported {
                CodecFormat::VP8 => decoding.ability_vp8 = 0,
                CodecFormat::VP9 => decoding.ability_vp9 = 0,
                CodecFormat::AV1 => decoding.ability_av1 = 0,
                CodecFormat::H264 => decoding.ability_h264 = 0,
                CodecFormat::H265 => decoding.ability_h265 = 0,
                _ => {}
            }
        }
        decoding
    }

    pub fn new(format: CodecFormat, _luid: Option<i64>) -> Decoder {
        log::info!("try create new decoder, format: {format:?}, _luid: {_luid:?}");
        let (mut vp8, mut vp9, mut av1) = (None, None, None);
        #[cfg(feature = "hwcodec")]
        let (mut h264_ram, mut h265_ram) = (None, None);
        #[cfg(feature = "vram")]
        let (mut h264_vram, mut h265_vram) = (None, None);
        #[cfg(feature = "mediacodec")]
        let (mut h264_media_codec, mut h265_media_codec) = (None, None);
        let mut valid = false;

        match format {
            CodecFormat::VP8 => {
                match VpxDecoder::new(VpxDecoderConfig {
                    codec: VpxVideoCodecId::VP8,
                }) {
                    Ok(v) => vp8 = Some(v),
                    Err(e) => log::error!("create VP8 decoder failed: {}", e),
                }
                valid = vp8.is_some();
            }
            CodecFormat::VP9 => {
                match VpxDecoder::new(VpxDecoderConfig {
                    codec: VpxVideoCodecId::VP9,
                }) {
                    Ok(v) => vp9 = Some(v),
                    Err(e) => log::error!("create VP9 decoder failed: {}", e),
                }
                valid = vp9.is_some();
            }
            CodecFormat::AV1 => {
                match AomDecoder::new() {
                    Ok(v) => av1 = Some(v),
                    Err(e) => log::error!("create AV1 decoder failed: {}", e),
                }
                valid = av1.is_some();
            }
            CodecFormat::H264 => {
                #[cfg(feature = "vram")]
                if !valid && enable_vram_option(false) && _luid.clone().unwrap_or_default() != 0 {
                    match VRamDecoder::new(format, _luid) {
                        Ok(v) => h264_vram = Some(v),
                        Err(e) => log::error!("create H264 vram decoder failed: {}", e),
                    }
                    valid = h264_vram.is_some();
                }
                #[cfg(feature = "hwcodec")]
                if !valid {
                    match HwRamDecoder::new(format) {
                        Ok(v) => h264_ram = Some(v),
                        Err(e) => log::error!("create H264 ram decoder failed: {}", e),
                    }
                    valid = h264_ram.is_some();
                }
                #[cfg(feature = "mediacodec")]
                if !valid && enable_hwcodec_option() {
                    h264_media_codec = MediaCodecDecoder::new(format);
                    if h264_media_codec.is_none() {
                        log::error!("create H264 media codec decoder failed");
                    }
                    valid = h264_media_codec.is_some();
                }
            }
            CodecFormat::H265 => {
                #[cfg(feature = "vram")]
                if !valid && enable_vram_option(false) && _luid.clone().unwrap_or_default() != 0 {
                    match VRamDecoder::new(format, _luid) {
                        Ok(v) => h265_vram = Some(v),
                        Err(e) => log::error!("create H265 vram decoder failed: {}", e),
                    }
                    valid = h265_vram.is_some();
                }
                #[cfg(feature = "hwcodec")]
                if !valid {
                    match HwRamDecoder::new(format) {
                        Ok(v) => h265_ram = Some(v),
                        Err(e) => log::error!("create H265 ram decoder failed: {}", e),
                    }
                    valid = h265_ram.is_some();
                }
                #[cfg(feature = "mediacodec")]
                if !valid && enable_hwcodec_option() {
                    h265_media_codec = MediaCodecDecoder::new(format);
                    if h265_media_codec.is_none() {
                        log::error!("create H265 media codec decoder failed");
                    }
                    valid = h265_media_codec.is_some();
                }
            }
            CodecFormat::Unknown => {
                log::error!("unknown codec format, cannot create decoder");
            }
        }
        if !valid {
            log::error!("failed to create {format:?} decoder");
        } else {
            log::info!("create {format:?} decoder success");
        }
        Decoder {
            vp8,
            vp9,
            av1,
            #[cfg(feature = "hwcodec")]
            h264_ram,
            #[cfg(feature = "hwcodec")]
            h265_ram,
            #[cfg(feature = "vram")]
            h264_vram,
            #[cfg(feature = "vram")]
            h265_vram,
            #[cfg(feature = "mediacodec")]
            h264_media_codec,
            #[cfg(feature = "mediacodec")]
            h265_media_codec,
            format,
            valid,
            #[cfg(feature = "hwcodec")]
            i420: vec![],
        }
    }

    pub fn format(&self) -> CodecFormat {
        self.format
    }

    pub fn valid(&self) -> bool {
        self.valid
    }

    /// Whether the decoder outputs GPU textures (the D3D11 vram path).
    pub fn is_vram(&self) -> bool {
        #[cfg(feature = "vram")]
        if self.h264_vram.is_some() || self.h265_vram.is_some() {
            return true;
        }
        false
    }

    /// The decoder in use, for logs: "vram/<driver>" (GPU texture output), "hwram/<FFmpeg
    /// decoder>/<device>", "vpx", "aom", "other" (MediaCodec) or "none".
    pub fn describe(&self) -> String {
        #[cfg(feature = "vram")]
        if let Some(d) = self.h264_vram.as_ref().or(self.h265_vram.as_ref()) {
            return format!("vram/{}", d.driver());
        }
        #[cfg(feature = "hwcodec")]
        if let Some(d) = self.h264_ram.as_ref().or(self.h265_ram.as_ref()) {
            return format!("hwram/{}/{:?}", d.info.name, d.info.hwdevice);
        }
        if self.vp8.is_some() || self.vp9.is_some() {
            return "vpx".to_owned();
        }
        if self.av1.is_some() {
            return "aom".to_owned();
        }
        if self.valid { "other" } else { "none" }.to_owned()
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    //
    // `want_output == false`: the caller will not show this picture (present pacing). It is
    // still decoded, since later frames reference it, but not converted or handed out, and the
    // result is `DecodeOutput::DecodedNoOutput` (a success). `rgb` / `texture` keep the previous
    // picture then.
    pub fn handle_video_frame(
        &mut self,
        frame: &video_frame::Union,
        rgb: &mut ImageRgb,
        _texture: &mut ImageTexture,
        _pixelbuffer: &mut bool,
        chroma: &mut Option<Chroma>,
        want_output: bool,
    ) -> ResultType<DecodeOutput> {
        match frame {
            video_frame::Union::Vp8s(vp8s) => {
                if let Some(vp8) = &mut self.vp8 {
                    Decoder::handle_vpxs_video_frame(vp8, vp8s, rgb, chroma, want_output)
                } else {
                    bail!("vp8 decoder not available");
                }
            }
            video_frame::Union::Vp9s(vp9s) => {
                if let Some(vp9) = &mut self.vp9 {
                    Decoder::handle_vpxs_video_frame(vp9, vp9s, rgb, chroma, want_output)
                } else {
                    bail!("vp9 decoder not available");
                }
            }
            video_frame::Union::Av1s(av1s) => {
                if let Some(av1) = &mut self.av1 {
                    Decoder::handle_av1s_video_frame(av1, av1s, rgb, chroma, want_output)
                } else {
                    bail!("av1 decoder not available");
                }
            }
            #[cfg(any(feature = "hwcodec", feature = "vram"))]
            video_frame::Union::H264s(h264s) => {
                *chroma = Some(Chroma::I420);
                #[cfg(feature = "vram")]
                if let Some(decoder) = &mut self.h264_vram {
                    *_pixelbuffer = false;
                    return Decoder::handle_vram_video_frame(
                        decoder,
                        h264s,
                        _texture,
                        want_output,
                    );
                }
                #[cfg(feature = "hwcodec")]
                if let Some(decoder) = &mut self.h264_ram {
                    return Decoder::handle_hwram_video_frame(
                        decoder,
                        h264s,
                        rgb,
                        &mut self.i420,
                        want_output,
                    );
                }
                Err(anyhow!("don't support h264!"))
            }
            #[cfg(any(feature = "hwcodec", feature = "vram"))]
            video_frame::Union::H265s(h265s) => {
                *chroma = Some(Chroma::I420);
                #[cfg(feature = "vram")]
                if let Some(decoder) = &mut self.h265_vram {
                    *_pixelbuffer = false;
                    return Decoder::handle_vram_video_frame(
                        decoder,
                        h265s,
                        _texture,
                        want_output,
                    );
                }
                #[cfg(feature = "hwcodec")]
                if let Some(decoder) = &mut self.h265_ram {
                    return Decoder::handle_hwram_video_frame(
                        decoder,
                        h265s,
                        rgb,
                        &mut self.i420,
                        want_output,
                    );
                }
                Err(anyhow!("don't support h265!"))
            }
            #[cfg(feature = "mediacodec")]
            video_frame::Union::H264s(h264s) => {
                *chroma = Some(Chroma::I420);
                if let Some(decoder) = &mut self.h264_media_codec {
                    Decoder::handle_mediacodec_video_frame(decoder, h264s, rgb, want_output)
                } else {
                    Err(anyhow!("don't support h264!"))
                }
            }
            #[cfg(feature = "mediacodec")]
            video_frame::Union::H265s(h265s) => {
                *chroma = Some(Chroma::I420);
                if let Some(decoder) = &mut self.h265_media_codec {
                    Decoder::handle_mediacodec_video_frame(decoder, h265s, rgb, want_output)
                } else {
                    Err(anyhow!("don't support h265!"))
                }
            }
            _ => Err(anyhow!("unsupported video frame type!")),
        }
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    fn handle_vpxs_video_frame(
        decoder: &mut VpxDecoder,
        vpxs: &EncodedVideoFrames,
        rgb: &mut ImageRgb,
        chroma: &mut Option<Chroma>,
        want_output: bool,
    ) -> ResultType<DecodeOutput> {
        let mut last_frame = vpxcodec::Image::new();
        for vpx in vpxs.frames.iter() {
            for frame in decoder.decode(&vpx.data)? {
                drop(last_frame);
                last_frame = frame;
            }
        }
        for frame in decoder.flush()? {
            drop(last_frame);
            last_frame = frame;
        }
        if last_frame.is_null() {
            Ok(DecodeOutput::NoFrame)
        } else {
            *chroma = Some(last_frame.chroma());
            if !want_output {
                return Ok(DecodeOutput::DecodedNoOutput);
            }
            last_frame.to(rgb);
            Ok(DecodeOutput::Output)
        }
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    fn handle_av1s_video_frame(
        decoder: &mut AomDecoder,
        av1s: &EncodedVideoFrames,
        rgb: &mut ImageRgb,
        chroma: &mut Option<Chroma>,
        want_output: bool,
    ) -> ResultType<DecodeOutput> {
        let mut last_frame = aom::Image::new();
        for av1 in av1s.frames.iter() {
            for frame in decoder.decode(&av1.data)? {
                drop(last_frame);
                last_frame = frame;
            }
        }
        for frame in decoder.flush()? {
            drop(last_frame);
            last_frame = frame;
        }
        if last_frame.is_null() {
            Ok(DecodeOutput::NoFrame)
        } else {
            *chroma = Some(last_frame.chroma());
            if !want_output {
                return Ok(DecodeOutput::DecodedNoOutput);
            }
            last_frame.to(rgb);
            Ok(DecodeOutput::Output)
        }
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    //
    // Converts only the last image of each `decode()` call (the images borrow the decoder, so
    // none can be kept across the next packet's call), and none without output.
    #[cfg(feature = "hwcodec")]
    fn handle_hwram_video_frame(
        decoder: &mut HwRamDecoder,
        frames: &EncodedVideoFrames,
        rgb: &mut ImageRgb,
        i420: &mut Vec<u8>,
        want_output: bool,
    ) -> ResultType<DecodeOutput> {
        let mut converted = false;
        let mut decoded = false;
        for h264 in frames.frames.iter() {
            if let Some(image) = decoder.decode(&h264.data)?.last() {
                decoded = true;
                if want_output && image.to_fmt(rgb, i420).is_ok() {
                    converted = true;
                }
            }
        }
        Ok(if converted {
            DecodeOutput::Output
        } else if decoded && !want_output {
            DecodeOutput::DecodedNoOutput
        } else {
            DecodeOutput::NoFrame
        })
    }

    #[cfg(feature = "vram")]
    fn handle_vram_video_frame(
        decoder: &mut VRamDecoder,
        frames: &EncodedVideoFrames,
        texture: &mut ImageTexture,
        want_output: bool,
    ) -> ResultType<DecodeOutput> {
        let mut ret = DecodeOutput::NoFrame;
        for h26x in frames.frames.iter() {
            match decoder.decode_with_output(&h26x.data, want_output)? {
                Some(images) => {
                    for image in images {
                        *texture = ImageTexture {
                            texture: image.frame.texture,
                            w: image.frame.width as _,
                            h: image.frame.height as _,
                        };
                        ret = DecodeOutput::Output;
                    }
                }
                // Decoded on the GPU without conversion (FFMPEG driver).
                None => {
                    if ret == DecodeOutput::NoFrame {
                        ret = DecodeOutput::DecodedNoOutput;
                    }
                }
            }
        }
        return Ok(ret);
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    #[cfg(feature = "mediacodec")]
    fn handle_mediacodec_video_frame(
        decoder: &mut MediaCodecDecoder,
        frames: &EncodedVideoFrames,
        rgb: &mut ImageRgb,
        want_output: bool,
    ) -> ResultType<DecodeOutput> {
        for h264 in frames.frames.iter() {
            return decoder.decode(&h264.data, rgb, want_output);
        }
        return Ok(DecodeOutput::NoFrame);
    }

    fn preference(id: Option<&str>) -> (PreferCodec, Chroma) {
        let id = id.unwrap_or_default();
        if id.is_empty() {
            return (PreferCodec::Auto, Chroma::I420);
        }
        let options = PeerConfig::load(id).options;
        let codec = options
            .get("codec-preference")
            .map_or("".to_owned(), |c| c.to_owned());
        let codec = if codec == "vp8" {
            PreferCodec::VP8
        } else if codec == "vp9" {
            PreferCodec::VP9
        } else if codec == "av1" {
            PreferCodec::AV1
        } else if codec == "h264" {
            PreferCodec::H264
        } else if codec == "h265" {
            PreferCodec::H265
        } else {
            PreferCodec::Auto
        };
        let chroma = if options.get("i444") == Some(&"Y".to_string()) {
            Chroma::I444
        } else {
            Chroma::I420
        };
        (codec, chroma)
    }
}

#[cfg(any(feature = "hwcodec", feature = "mediacodec"))]
pub fn enable_hwcodec_option() -> bool {
    use base::config::keys::OPTION_ENABLE_HWCODEC;

    if !cfg!(target_os = "ios") {
        return option2bool(
            OPTION_ENABLE_HWCODEC,
            &Config::get_option(OPTION_ENABLE_HWCODEC),
        );
    }
    false
}
#[cfg(feature = "vram")]
pub fn enable_vram_option(encode: bool) -> bool {
    use base::config::keys::OPTION_ENABLE_HWCODEC;

    if cfg!(windows) {
        let enable = option2bool(
            OPTION_ENABLE_HWCODEC,
            &Config::get_option(OPTION_ENABLE_HWCODEC),
        );
        if encode {
            enable && enable_directx_capture()
        } else {
            enable && allow_d3d_render()
        }
    } else {
        false
    }
}

#[cfg(windows)]
pub fn enable_directx_capture() -> bool {
    use base::config::keys::OPTION_ENABLE_DIRECTX_CAPTURE as OPTION;
    option2bool(OPTION, &Config::get_option(OPTION))
}

#[cfg(windows)]
pub fn allow_d3d_render() -> bool {
    use base::config::keys::OPTION_ALLOW_D3D_RENDER as OPTION;
    option2bool(OPTION, &hbb_common::config::LocalConfig::get_option(OPTION))
}

/// Authorized video viewers (remote control, camera) on an internet address, kept by the server
/// (`wan_viewer_joined` / `wan_viewer_left`): the internet encoder profile is on while any is.
static WAN_VIEWERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Bumped on every join and leave, so a join followed by a leave is still seen as a change
/// (the count alone would read the same before and after).
static WAN_GENERATION: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn wan_viewer_joined() {
    use std::sync::atomic::Ordering::SeqCst;
    WAN_VIEWERS.fetch_add(1, SeqCst);
    WAN_GENERATION.fetch_add(1, SeqCst);
}

pub fn wan_viewer_left() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut n = WAN_VIEWERS.load(SeqCst);
    while n > 0 {
        match WAN_VIEWERS.compare_exchange_weak(n, n - 1, SeqCst, SeqCst) {
            Ok(_) => break,
            Err(now) => n = now,
        }
    }
    WAN_GENERATION.fetch_add(1, SeqCst);
}

pub fn wan_viewers() -> usize {
    WAN_VIEWERS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Changes whenever an internet viewer joins or leaves (see `WAN_GENERATION`).
pub fn wan_generation() -> usize {
    WAN_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

/// Host option `wan-encoder-profile`: true while an internet video viewer is connected and the
/// option is not "same". Then `nvenc_nominal_fps` and `nvenc_vbv_frames` return 0 (the encoders
/// open as in the 2026-11-17 baseline build) and the server's refreshes restart capture. Read
/// when an encoder is created (and per refresh by the server).
pub fn wan_encoder_profile() -> bool {
    wan_viewers() > 0
        && Config::get_option(base::config::keys::OPTION_WAN_ENCODER_PROFILE).trim() != "same"
}

/// Host option `nvenc-vbv-frames` (Windows): VBV size of nvenc encoders in frames, 0 (default,
/// also for anything unparsable) keeps FFmpeg's default VBV. Read when an encoder is created.
/// VBV and static refine only go on together (roadmap M14): `enable-static-refine=N` turns
/// both off, and static refine is on exactly when this is > 0.
pub fn nvenc_vbv_frames() -> i32 {
    #[cfg(windows)]
    {
        use base::config::keys::{OPTION_ENABLE_STATIC_REFINE, OPTION_NVENC_VBV_FRAMES};
        if wan_encoder_profile() || Config::get_option(OPTION_ENABLE_STATIC_REFINE) == "N" {
            return 0;
        }
        Config::get_option(OPTION_NVENC_VBV_FRAMES)
            .trim()
            .parse::<i32>()
            .unwrap_or(0)
            .clamp(0, 60)
    }
    #[cfg(not(windows))]
    0
}

/// Host option `nvenc-nominal-fps` (Windows): the frame rate nvenc encoders (FFmpeg VRAM/RAM and
/// the NVENC SDK driver) are opened at, with their bitrate rescaled to the running frame rate
/// (`EncoderApi::set_fps`, roadmap M7). 0 (default, also for anything unparsable) keeps today's
/// open at 30 fps without rescaling; other values are clamped to 10-120. Read when an encoder is
/// created.
pub fn nvenc_nominal_fps() -> u32 {
    #[cfg(windows)]
    {
        use base::config::keys::OPTION_NVENC_NOMINAL_FPS;
        if wan_encoder_profile() {
            return 0;
        }
        match Config::get_option(OPTION_NVENC_NOMINAL_FPS)
            .trim()
            .parse::<u32>()
            .unwrap_or(0)
        {
            0 => 0,
            v => v.clamp(10, 144),
        }
    }
    #[cfg(not(windows))]
    0
}

/// Host option `enable-nvenc-rfi` (Windows, roadmap M22): reference frame invalidation for live
/// UDP lanes, and HEVC on NVIDIA opened as the NV SDK driver. On unless "N" (b23).
pub fn enable_nvenc_rfi() -> bool {
    #[cfg(windows)]
    {
        Config::get_option(base::config::keys::OPTION_ENABLE_NVENC_RFI) != "N"
    }
    #[cfg(not(windows))]
    false
}

/// b23: VBV size in frames of an NV SDK driver encoder opened now. With an internet viewer
/// `nvenc-vbv-frames`, or 2 when it is empty or unparsable (the internet encoder profile does not
/// turn it off here); otherwise as `nvenc_vbv_frames`. 0: the driver's default VBV.
pub fn nv_vbv_frames() -> i32 {
    #[cfg(windows)]
    {
        if wan_viewers() > 0 {
            return Config::get_option(base::config::keys::OPTION_NVENC_VBV_FRAMES)
                .trim()
                .parse::<i32>()
                .unwrap_or(2)
                .clamp(0, 60);
        }
        nvenc_vbv_frames()
    }
    #[cfg(not(windows))]
    0
}

/// b23, host option `nvenc-multipass` of the NV SDK driver: "quarter" 1 (two-pass quarter
/// resolution), "full" 2, anything else 0 (the preset's). Read when an encoder opens.
pub fn nvenc_multipass() -> i32 {
    #[cfg(windows)]
    {
        match Config::get_option(base::config::keys::OPTION_NVENC_MULTIPASS).trim() {
            "quarter" => 1,
            "full" => 2,
            _ => 0,
        }
    }
    #[cfg(not(windows))]
    0
}

/// b23, host option `nvenc-slices`: slices per picture of nvenc encoders, 1..=32, default 1.
pub fn nvenc_slices() -> i32 {
    #[cfg(windows)]
    {
        Config::get_option(base::config::keys::OPTION_NVENC_SLICES)
            .trim()
            .parse::<i32>()
            .unwrap_or(1)
            .clamp(1, 32)
    }
    #[cfg(not(windows))]
    1
}

/// b23 GDR, host option `enable-nvenc-gdr` (off unless "Y") with `enable-nvenc-rfi`: frames per
/// intra-refresh wave (`nvenc-gdr-frames`, default 8, clamped to 5..=60:
/// at least hwcodec's RFI DPB of 5, so the clean frame and those after it no longer list a lost
/// frame in their reference set); 0 when off.
pub fn nvenc_gdr_frames() -> i32 {
    #[cfg(windows)]
    {
        use base::config::keys::{OPTION_ENABLE_NVENC_GDR, OPTION_NVENC_GDR_FRAMES};
        if Config::get_option(OPTION_ENABLE_NVENC_GDR) != "Y" || !enable_nvenc_rfi() {
            return 0;
        }
        Config::get_option(OPTION_NVENC_GDR_FRAMES)
            .trim()
            .parse::<i32>()
            .unwrap_or(8)
            .clamp(5, 60)
    }
    #[cfg(not(windows))]
    0
}

/// b23 GDR, host option `nvenc-gdr-spspps`: SPS/PPS on a wave's first frame ("Y"; off by default).
pub fn nvenc_gdr_spspps() -> bool {
    #[cfg(windows)]
    {
        Config::get_option(base::config::keys::OPTION_NVENC_GDR_SPSPPS) == "Y"
    }
    #[cfg(not(windows))]
    false
}

/// b23: the NV SDK driver's VBV for `frames` frames at `kbps` and `fps`, in bits:
/// kbps * 1000 * frames / fps, at least one frame. 0 when `kbps` is 0.
pub fn nv_vbv_bits(kbps: u32, fps: u32, frames: i32) -> u32 {
    let fps = if fps == 0 { 30 } else { fps } as u64;
    let frames = frames.max(1) as u64;
    (kbps as u64 * 1000 * frames / fps).min(u32::MAX as u64) as u32
}

pub const BR_BEST: f32 = 1.5;
pub const BR_BALANCED: f32 = 0.67;
pub const BR_SPEED: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Quality {
    Best,
    Balanced,
    Low,
    Custom(f32),
}

impl Default for Quality {
    fn default() -> Self {
        Self::Balanced
    }
}

impl Quality {
    pub fn is_custom(&self) -> bool {
        match self {
            Quality::Custom(_) => true,
            _ => false,
        }
    }

    pub fn ratio(&self) -> f32 {
        match self {
            Quality::Best => BR_BEST,
            Quality::Balanced => BR_BALANCED,
            Quality::Low => BR_SPEED,
            Quality::Custom(v) => *v,
        }
    }
}

pub fn base_bitrate(width: u32, height: u32) -> u32 {
    const RESOLUTION_PRESETS: &[(u32, u32, u32)] = &[
        (640, 480, 400),     // VGA, 307k pixels
        (800, 600, 500),     // SVGA, 480k pixels
        (1024, 768, 800),    // XGA, 786k pixels
        (1280, 720, 1000),   // 720p, 921k pixels
        (1366, 768, 1100),   // HD, 1049k pixels
        (1440, 900, 1300),   // WXGA+, 1296k pixels
        (1600, 900, 1500),   // HD+, 1440k pixels
        (1920, 1080, 2073),  // 1080p, 2073k pixels
        (2048, 1080, 2200),  // 2K DCI, 2211k pixels
        (2560, 1440, 3000),  // 2K QHD, 3686k pixels
        (3440, 1440, 4000),  // UWQHD, 4953k pixels
        (3840, 2160, 5000),  // 4K UHD, 8294k pixels
        (7680, 4320, 12000), // 8K UHD, 33177k pixels
    ];
    let pixels = width * height;

    let (preset_pixels, preset_bitrate) = RESOLUTION_PRESETS
        .iter()
        .map(|(w, h, bitrate)| (w * h, bitrate))
        .min_by_key(|(preset_pixels, _)| {
            if *preset_pixels >= pixels {
                preset_pixels - pixels
            } else {
                pixels - preset_pixels
            }
        })
        .unwrap_or(((1920 * 1080) as u32, &2073)); // default 1080p

    let bitrate = (*preset_bitrate as f32 * (pixels as f32 / preset_pixels as f32)).round() as u32;

    #[cfg(target_os = "android")]
    {
        let fix = crate::Display::fix_quality() as u32;
        log::debug!("Android screen, fix quality:{}", fix);
        bitrate * fix
    }
    #[cfg(not(target_os = "android"))]
    {
        bitrate
    }
}

pub fn codec_thread_num(limit: usize) -> usize {
    let max: usize = num_cpus::get();
    let mut res;
    let info;
    let mut s = System::new();
    s.refresh_memory();
    let memory = s.available_memory() / 1024 / 1024 / 1024;
    #[cfg(windows)]
    {
        res = 0;
        let percent = base::platform::windows::cpu_uage_one_minute();
        info = format!("cpu usage: {:?}", percent);
        if let Some(pecent) = percent {
            if pecent < 100.0 {
                res = ((100.0 - pecent) * (max as f64) / 200.0).round() as usize;
            }
        }
    }
    #[cfg(not(windows))]
    {
        s.refresh_cpu_usage();
        // https://man7.org/linux/man-pages/man3/getloadavg.3.html
        let avg = s.load_average();
        info = format!("cpu loadavg: {}", avg.one);
        res = (((max as f64) - avg.one) * 0.5).round() as usize;
    }
    res = std::cmp::min(res, max / 2);
    res = std::cmp::min(res, memory as usize / 2);
    //  Use common thread count
    res = match res {
        _ if res >= 64 => 64,
        _ if res >= 32 => 32,
        _ if res >= 16 => 16,
        _ if res >= 8 => 8,
        _ if res >= 4 => 4,
        _ if res >= 2 => 2,
        _ => 1,
    };
    // https://aomedia.googlesource.com/aom/+/refs/heads/main/av1/av1_cx_iface.c#677
    // https://aomedia.googlesource.com/aom/+/refs/heads/main/aom_util/aom_thread.h#26
    // https://chromium.googlesource.com/webm/libvpx/+/refs/heads/main/vp8/vp8_cx_iface.c#148
    // https://chromium.googlesource.com/webm/libvpx/+/refs/heads/main/vp9/vp9_cx_iface.c#190
    // https://github.com/FFmpeg/FFmpeg/blob/7c16bf0829802534004326c8e65fb6cdbdb634fa/libavcodec/pthread.c#L65
    // https://github.com/FFmpeg/FFmpeg/blob/7c16bf0829802534004326c8e65fb6cdbdb634fa/libavcodec/pthread_internal.h#L26
    // libaom: MAX_NUM_THREADS = 64
    // libvpx: MAX_NUM_THREADS = 64
    // ffmpeg: MAX_AUTO_THREADS = 16
    res = std::cmp::min(res, limit);
    // avoid frequent log
    let log = match THREAD_LOG_TIME.lock().unwrap().clone() {
        Some(instant) => instant.elapsed().as_secs() > 1,
        None => true,
    };
    if log {
        log::info!("cpu num: {max}, {info}, available memory: {memory}G, codec thread: {res}");
        *THREAD_LOG_TIME.lock().unwrap() = Some(Instant::now());
    }
    res
}

fn disable_av1() -> bool {
    // aom is very slow for x86 sciter version on windows x64
    // disable it for all 32 bit platforms
    std::mem::size_of::<usize>() == 4
}

#[cfg(not(target_os = "ios"))]
pub fn test_av1() {
    use base::config::keys::OPTION_AV1_TEST;
    use hbb_common::rand::Rng;
    use std::{sync::Once, time::Duration};

    if disable_av1() || !Config::get_option(OPTION_AV1_TEST).is_empty() {
        log::info!("skip test av1");
        return;
    }

    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let f = || {
            let (width, height, quality, keyframe_interval, i444) = (1920, 1080, 1.0, None, false);
            let frame_count = 10;
            let block_size = 300;
            let move_step = 50;
            let generate_fake_data =
                |frame_index: u32, dst_fmt: EncodeYuvFormat| -> ResultType<Vec<u8>> {
                    let mut rng = hbb_common::rand::thread_rng();
                    let mut bgra = vec![0u8; (width * height * 4) as usize];
                    let gradient = frame_index as f32 / frame_count as f32;
                    // floating block
                    let x0 = (frame_index * move_step) % (width - block_size);
                    let y0 = (frame_index * move_step) % (height - block_size);
                    // Fill the block with random colors
                    for y in 0..block_size {
                        for x in 0..block_size {
                            let index = (((y0 + y) * width + x0 + x) * 4) as usize;
                            if index + 3 < bgra.len() {
                                let noise = rng.gen_range(0..255) as f32 / 255.0;
                                let value = (255.0 * gradient + noise * 50.0) as u8;
                                bgra[index] = value;
                                bgra[index + 1] = value;
                                bgra[index + 2] = value;
                                bgra[index + 3] = 255;
                            }
                        }
                    }
                    let dst_stride_y = dst_fmt.stride[0];
                    let dst_stride_uv = dst_fmt.stride[1];
                    let mut dst = vec![0u8; (dst_fmt.h * dst_stride_y * 2) as usize];
                    let dst_y = dst.as_mut_ptr();
                    let dst_u = dst[dst_fmt.u..].as_mut_ptr();
                    let dst_v = dst[dst_fmt.v..].as_mut_ptr();
                    let res = unsafe {
                        crate::ARGBToI420(
                            bgra.as_ptr(),
                            (width * 4) as _,
                            dst_y,
                            dst_stride_y as _,
                            dst_u,
                            dst_stride_uv as _,
                            dst_v,
                            dst_stride_uv as _,
                            width as _,
                            height as _,
                        )
                    };
                    if res != 0 {
                        bail!("ARGBToI420 failed: {}", res);
                    }
                    Ok(dst)
                };
            let Ok(mut av1) = AomEncoder::new(
                EncoderCfg::AOM(AomEncoderConfig {
                    width,
                    height,
                    quality,
                    keyframe_interval,
                }),
                i444,
            ) else {
                return false;
            };
            let mut key_frame_time = Duration::ZERO;
            let mut non_key_frame_time_sum = Duration::ZERO;
            let pts = Instant::now();
            let yuvfmt = av1.yuvfmt();
            for i in 0..frame_count {
                let Ok(yuv) = generate_fake_data(i, yuvfmt.clone()) else {
                    return false;
                };
                let start = Instant::now();
                if av1
                    .encode(pts.elapsed().as_millis() as _, &yuv, super::STRIDE_ALIGN)
                    .is_err()
                {
                    log::debug!("av1 encode failed");
                    if i == 0 {
                        return false;
                    }
                }
                if i == 0 {
                    key_frame_time = start.elapsed();
                } else {
                    non_key_frame_time_sum += start.elapsed();
                }
            }
            let non_key_frame_time = non_key_frame_time_sum / (frame_count - 1);
            log::info!(
                "av1 time: key: {:?}, non-key: {:?}, consume: {:?}",
                key_frame_time,
                non_key_frame_time,
                pts.elapsed()
            );
            key_frame_time < Duration::from_millis(90)
                && non_key_frame_time < Duration::from_millis(30)
        };
        std::thread::spawn(move || {
            let v = f();
            Config::set_option(
                OPTION_AV1_TEST.to_string(),
                if v { "Y" } else { "N" }.to_string(),
            );
        });
    });
}
