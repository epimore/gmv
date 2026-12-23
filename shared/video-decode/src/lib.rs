use std::{io, slice};

use base::bytes::{Bytes, BytesMut};
use gmv_protocol::stream::v1::VideoCodec;
use rsmpeg::{
    avcodec::{AVCodec, AVCodecContext, AVPacket},
    avutil::{AVFrame, AVRational},
    error::RsmpegError,
    ffi::{self, AVCodecID_AV_CODEC_ID_H264, AVCodecID_AV_CODEC_ID_HEVC},
    swscale::SwsContext,
};

const RGB24: i32 = ffi::AVPixelFormat_AV_PIX_FMT_RGB24;

/// Decoder for bounded in-memory Annex B packets. It never opens an AVIO source.
pub struct VideoDecoder {
    codec: AVCodecContext,
    conversion: Option<Conversion>,
    max_width: u32,
    max_height: u32,
}

#[derive(Debug)]
pub struct RgbFrame {
    pub pixels: Bytes,
    pub width: u32,
    pub height: u32,
    pub pts: i64,
}

struct Conversion {
    context: SwsContext,
    output: AVFrame,
    format: i32,
    color_matrix: i32,
    full_range: bool,
}

impl VideoDecoder {
    pub fn new(
        codec: VideoCodec,
        time_base: (u32, u32),
        max_width: u32,
        max_height: u32,
    ) -> io::Result<Self> {
        let id = match codec {
            VideoCodec::H264 => AVCodecID_AV_CODEC_ID_H264,
            VideoCodec::H265 => AVCodecID_AV_CODEC_ID_HEVC,
            VideoCodec::Unspecified => return Err(invalid("unsupported video codec")),
        };
        let (numerator, denominator) = time_base;
        let rational = AVRational {
            num: i32::try_from(numerator).map_err(io::Error::other)?,
            den: i32::try_from(denominator).map_err(io::Error::other)?,
        };
        if numerator == 0
            || denominator == 0
            || !(1..=4096).contains(&max_width)
            || !(1..=4096).contains(&max_height)
        {
            return Err(invalid("invalid video decoder dimensions or time base"));
        }
        let implementation =
            AVCodec::find_decoder(id).ok_or_else(|| invalid("video decoder is unavailable"))?;
        let mut codec = AVCodecContext::new(&implementation);
        // Bound allocation before any bitstream data is parsed. Coded dimensions
        // may be padded to a macroblock or coding-tree boundary.
        unsafe {
            let context = &mut *codec.as_mut_ptr();
            context.pkt_timebase = rational;
            context.max_pixels = i64::from(max_width.next_multiple_of(64))
                * i64::from(max_height.next_multiple_of(64));
            context.thread_count = 1;
            context.err_recognition = ffi::AV_EF_EXPLODE as i32;
        }
        codec.open(None).map_err(io::Error::other)?;
        Ok(Self {
            codec,
            conversion: None,
            max_width,
            max_height,
        })
    }

    pub fn decode(
        &mut self,
        bytes: &[u8],
        parameter_sets: &[u8],
        pts: i64,
        dts: i64,
    ) -> io::Result<Vec<RgbFrame>> {
        if bytes.is_empty() || bytes.len() > 8 * 1024 * 1024 || parameter_sets.len() > 64 * 1024 {
            return Err(invalid("encoded video packet exceeds its size limit"));
        }
        let packet_size = parameter_sets.len() + bytes.len();
        let mut packet = AVPacket::new();
        // av_new_packet supplies FFmpeg's required zeroed tail padding.
        unsafe {
            if ffi::av_new_packet(packet.as_mut_ptr(), packet_size as i32) < 0 {
                return Err(io::Error::other("FFmpeg video packet allocation failed"));
            }
            let data = slice::from_raw_parts_mut(packet.data, packet_size);
            data[..parameter_sets.len()].copy_from_slice(parameter_sets);
            data[parameter_sets.len()..].copy_from_slice(bytes);
            let packet = &mut *packet.as_mut_ptr();
            packet.pts = pts;
            packet.dts = dts;
        }
        self.codec
            .send_packet(Some(&packet))
            .map_err(io::Error::other)?;
        self.receive()
    }

    pub fn finish(&mut self) -> io::Result<Vec<RgbFrame>> {
        self.codec.send_packet(None).map_err(io::Error::other)?;
        self.receive()
    }

    fn receive(&mut self) -> io::Result<Vec<RgbFrame>> {
        let mut output = Vec::new();
        loop {
            match self.codec.receive_frame() {
                Ok(frame) => output.push(self.rgb(&frame)?),
                Err(RsmpegError::DecoderDrainError | RsmpegError::DecoderFlushedError) => {
                    return Ok(output);
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
    }

    fn rgb(&mut self, frame: &AVFrame) -> io::Result<RgbFrame> {
        let width = u32::try_from(frame.width).map_err(io::Error::other)?;
        let height = u32::try_from(frame.height).map_err(io::Error::other)?;
        if width == 0 || width > self.max_width || height == 0 || height > self.max_height {
            return Err(invalid("decoded dimensions exceed the video budget"));
        }
        let pts = if frame.pts == ffi::AV_NOPTS_VALUE {
            return Err(invalid("decoded video frame has no presentation timestamp"));
        } else {
            frame.pts
        };
        if frame.decode_error_flags != 0 || frame.flags & ffi::AV_FRAME_FLAG_CORRUPT as i32 != 0 {
            return Err(invalid("video reference or decoded frame is corrupt"));
        }
        let color_matrix = match frame.colorspace {
            ffi::AVColorSpace_AVCOL_SPC_BT709 => ffi::SWS_CS_ITU709,
            ffi::AVColorSpace_AVCOL_SPC_BT2020_NCL => ffi::SWS_CS_BT2020,
            ffi::AVColorSpace_AVCOL_SPC_SMPTE240M => ffi::SWS_CS_SMPTE240M,
            _ => ffi::SWS_CS_DEFAULT,
        } as i32;
        let full_range = frame.color_range == ffi::AVColorRange_AVCOL_RANGE_JPEG;
        if self.conversion.as_ref().is_none_or(|conversion| {
            conversion.output.width != frame.width
                || conversion.output.height != frame.height
                || conversion.format != frame.format
                || conversion.color_matrix != color_matrix
                || conversion.full_range != full_range
        }) {
            let mut context = SwsContext::get_context(
                frame.width,
                frame.height,
                frame.format,
                frame.width,
                frame.height,
                RGB24,
                ffi::SWS_BILINEAR,
            )
            .ok_or_else(|| invalid("decoded pixel format cannot be converted to RGB24"))?;
            // swscale owns the context and the static coefficient table.
            unsafe {
                let coefficients = ffi::sws_getCoefficients(color_matrix);
                if ffi::sws_setColorspaceDetails(
                    context.as_mut_ptr(),
                    coefficients,
                    i32::from(full_range),
                    coefficients,
                    1,
                    0,
                    1 << 16,
                    1 << 16,
                ) < 0
                {
                    return Err(invalid("decoded color matrix cannot be converted to RGB24"));
                }
            }
            let mut output = AVFrame::new();
            output.set_format(RGB24);
            output.set_width(frame.width);
            output.set_height(frame.height);
            output.alloc_buffer().map_err(io::Error::other)?;
            self.conversion = Some(Conversion {
                context,
                output,
                format: frame.format,
                color_matrix,
                full_range,
            });
        }
        let conversion = self
            .conversion
            .as_mut()
            .expect("RGB conversion initialized");
        conversion
            .context
            .scale_frame(frame, 0, frame.height, &mut conversion.output)
            .map_err(io::Error::other)?;
        let stride = conversion.output.linesize[0] as usize;
        let row_bytes = (width * 3) as usize;
        let mut pixels = BytesMut::with_capacity(row_bytes * height as usize);
        for row in 0..height as usize {
            // av_frame_get_buffer allocated height aligned rows with this stride.
            let data = unsafe {
                slice::from_raw_parts(conversion.output.data[0].add(row * stride), row_bytes)
            };
            pixels.extend_from_slice(data);
        }
        Ok(RgbFrame {
            pixels: pixels.freeze(),
            width,
            height,
            pts,
        })
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
