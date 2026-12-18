//! 豆包流式语音识别（火山引擎 sauc v3）的二进制帧编解码。
//!
//! 帧 = 4 字节帧头 + [序号 int32 BE] + [事件 int32 BE] + 负载长度 uint32 BE + 负载
//!
//! 帧头：
//! - 第 0 字节：高 4 位协议版本（1），低 4 位帧头长度（单位 4 字节，1 即 4 字节）
//! - 第 1 字节：高 4 位消息类型，低 4 位标志
//! - 第 2 字节：高 4 位序列化方式（0 无，1 JSON），低 4 位压缩方式（0 无，1 gzip）
//! - 第 3 字节：保留
//!
//! 标志位：bit0 = 带序号，bit1 = 最后一包，bit2 = 带事件号。
//! 官方示例代码用 0b0011（带负序号）标记最后一包；页面摘要写的是 0b0010（不带序号）。
//! 两种都支持，见 [`LastPacketStyle`]，第 0 阶段实测后再定默认值。

use std::io::{Read, Write};

use anyhow::{anyhow, bail, Context, Result};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};

pub const PROTOCOL_VERSION: u8 = 0b0001;

pub const MSG_FULL_CLIENT_REQUEST: u8 = 0b0001;
pub const MSG_AUDIO_ONLY_REQUEST: u8 = 0b0010;
pub const MSG_FULL_SERVER_RESPONSE: u8 = 0b1001;
pub const MSG_SERVER_ERROR: u8 = 0b1111;

pub const FLAG_HAS_SEQUENCE: u8 = 0b0001;
pub const FLAG_LAST: u8 = 0b0010;
pub const FLAG_HAS_EVENT: u8 = 0b0100;

pub const SER_NONE: u8 = 0b0000;
pub const SER_JSON: u8 = 0b0001;

#[allow(dead_code)]
pub const COMP_NONE: u8 = 0b0000;
pub const COMP_GZIP: u8 = 0b0001;

/// 最后一包的标记方式
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum LastPacketStyle {
    /// 标志 0b0011，序号取负（官方示例代码的写法）
    NegativeSequence,
    /// 标志 0b0010，不带序号（页面摘要的写法）
    NoSequence,
}

fn header(msg_type: u8, flags: u8, serialization: u8, compression: u8) -> [u8; 4] {
    [
        (PROTOCOL_VERSION << 4) | 0b0001,
        (msg_type << 4) | (flags & 0x0f),
        (serialization << 4) | (compression & 0x0f),
        0x00,
    ]
}

pub fn gzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(data.len() / 2 + 16), Compression::fast());
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

pub fn gunzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() * 4);
    GzDecoder::new(data).read_to_end(&mut out).context("gzip 解压失败")?;
    Ok(out)
}

/// 首包：完整客户端请求（JSON + gzip，带正序号）
pub fn encode_full_request(json: &serde_json::Value, sequence: i32) -> Result<Vec<u8>> {
    let payload = gzip(&serde_json::to_vec(json)?)?;
    let mut frame = Vec::with_capacity(12 + payload.len());
    frame.extend_from_slice(&header(MSG_FULL_CLIENT_REQUEST, FLAG_HAS_SEQUENCE, SER_JSON, COMP_GZIP));
    frame.extend_from_slice(&sequence.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// 音频包。`sequence` 为正数；`last` 为真时按 `style` 标记最后一包。
pub fn encode_audio(pcm: &[u8], sequence: i32, last: bool, style: LastPacketStyle) -> Result<Vec<u8>> {
    let payload = gzip(pcm)?;
    let mut frame = Vec::with_capacity(12 + payload.len());
    match (last, style) {
        (false, _) => {
            frame.extend_from_slice(&header(MSG_AUDIO_ONLY_REQUEST, FLAG_HAS_SEQUENCE, SER_NONE, COMP_GZIP));
            frame.extend_from_slice(&sequence.to_be_bytes());
        }
        (true, LastPacketStyle::NegativeSequence) => {
            frame.extend_from_slice(&header(
                MSG_AUDIO_ONLY_REQUEST,
                FLAG_HAS_SEQUENCE | FLAG_LAST,
                SER_NONE,
                COMP_GZIP,
            ));
            frame.extend_from_slice(&(-sequence.abs()).to_be_bytes());
        }
        (true, LastPacketStyle::NoSequence) => {
            frame.extend_from_slice(&header(MSG_AUDIO_ONLY_REQUEST, FLAG_LAST, SER_NONE, COMP_GZIP));
        }
    }
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// 解析后的服务端帧
#[derive(Debug, Clone, PartialEq)]
pub enum ServerFrame {
    Response {
        sequence: Option<i32>,
        event: Option<i32>,
        last: bool,
        /// 已解压；序列化方式为 JSON 时已解析
        json: Option<serde_json::Value>,
        raw: Vec<u8>,
    },
    Error {
        code: u32,
        message: String,
    },
}

fn take<'a>(buf: &'a [u8], pos: &mut usize, n: usize, what: &str) -> Result<&'a [u8]> {
    if buf.len() < *pos + n {
        bail!("服务端帧太短：读取{what}需要 {n} 字节，剩余 {} 字节", buf.len().saturating_sub(*pos));
    }
    let s = &buf[*pos..*pos + n];
    *pos += n;
    Ok(s)
}

fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

pub fn decode_server_frame(buf: &[u8]) -> Result<ServerFrame> {
    if buf.len() < 4 {
        bail!("服务端帧太短：{} 字节", buf.len());
    }
    let header_len = ((buf[0] & 0x0f) as usize) * 4;
    if header_len < 4 || buf.len() < header_len {
        bail!("帧头长度无效：{header_len}");
    }
    let msg_type = buf[1] >> 4;
    let flags = buf[1] & 0x0f;
    let serialization = buf[2] >> 4;
    let compression = buf[2] & 0x0f;
    let mut pos = header_len;

    match msg_type {
        MSG_SERVER_ERROR => {
            let code = be_u32(take(buf, &mut pos, 4, "错误码")?);
            let size = be_u32(take(buf, &mut pos, 4, "错误信息长度")?) as usize;
            let n = size.min(buf.len() - pos);
            let msg = take(buf, &mut pos, n, "错误信息")?;
            let msg = if compression == COMP_GZIP { gunzip(msg).unwrap_or_else(|_| msg.to_vec()) } else { msg.to_vec() };
            Ok(ServerFrame::Error { code, message: String::from_utf8_lossy(&msg).into_owned() })
        }
        MSG_FULL_SERVER_RESPONSE => {
            let sequence = if flags & FLAG_HAS_SEQUENCE != 0 {
                Some(be_u32(take(buf, &mut pos, 4, "序号")?) as i32)
            } else {
                None
            };
            let event = if flags & FLAG_HAS_EVENT != 0 {
                Some(be_u32(take(buf, &mut pos, 4, "事件号")?) as i32)
            } else {
                None
            };
            let size = be_u32(take(buf, &mut pos, 4, "负载长度")?) as usize;
            let payload = take(buf, &mut pos, size, "负载")?;
            let raw = if compression == COMP_GZIP { gunzip(payload)? } else { payload.to_vec() };
            let json = if serialization == SER_JSON && !raw.is_empty() {
                Some(serde_json::from_slice(&raw).map_err(|e| anyhow!("响应 JSON 解析失败：{e}"))?)
            } else {
                None
            };
            let last = flags & FLAG_LAST != 0 || sequence.is_some_and(|s| s < 0);
            Ok(ServerFrame::Response { sequence, event, last, json, raw })
        }
        other => bail!("未知的服务端消息类型：{other:#06b}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_request_layout() {
        let f = encode_full_request(&serde_json::json!({"a": 1}), 1).unwrap();
        assert_eq!(&f[..4], &[0x11, 0x11, 0x11, 0x00]);
        assert_eq!(&f[4..8], &1i32.to_be_bytes());
        let size = be_u32(&f[8..12]) as usize;
        assert_eq!(size, f.len() - 12);
        let json: serde_json::Value = serde_json::from_slice(&gunzip(&f[12..]).unwrap()).unwrap();
        assert_eq!(json["a"], 1);
    }

    #[test]
    fn audio_packets() {
        let pcm = vec![1u8, 2, 3, 4];
        let mid = encode_audio(&pcm, 5, false, LastPacketStyle::NegativeSequence).unwrap();
        assert_eq!(&mid[..4], &[0x11, 0x21, 0x01, 0x00]);
        assert_eq!(&mid[4..8], &5i32.to_be_bytes());

        let last = encode_audio(&pcm, 6, true, LastPacketStyle::NegativeSequence).unwrap();
        assert_eq!(last[1], 0x23);
        assert_eq!(&last[4..8], &(-6i32).to_be_bytes());
        assert_eq!(gunzip(&last[12..]).unwrap(), pcm);

        let last2 = encode_audio(&pcm, 6, true, LastPacketStyle::NoSequence).unwrap();
        assert_eq!(last2[1], 0x22);
        let size = be_u32(&last2[4..8]) as usize;
        assert_eq!(size, last2.len() - 8);
    }

    fn server_response(flags: u8, seq: Option<i32>, json: &str) -> Vec<u8> {
        let payload = gzip(json.as_bytes()).unwrap();
        let mut f = header(MSG_FULL_SERVER_RESPONSE, flags, SER_JSON, COMP_GZIP).to_vec();
        if let Some(s) = seq {
            f.extend_from_slice(&s.to_be_bytes());
        }
        f.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        f.extend_from_slice(&payload);
        f
    }

    #[test]
    fn decode_partial_and_final() {
        let f = server_response(FLAG_HAS_SEQUENCE, Some(3), r#"{"result":{"text":"你好"}}"#);
        match decode_server_frame(&f).unwrap() {
            ServerFrame::Response { sequence, last, json, .. } => {
                assert_eq!(sequence, Some(3));
                assert!(!last);
                assert_eq!(json.unwrap()["result"]["text"], "你好");
            }
            other => panic!("{other:?}"),
        }
        let f = server_response(FLAG_HAS_SEQUENCE | FLAG_LAST, Some(-4), r#"{"result":{"text":"你好。"}}"#);
        assert!(matches!(decode_server_frame(&f).unwrap(), ServerFrame::Response { last: true, .. }));
    }

    #[test]
    fn decode_error() {
        let mut f = header(MSG_SERVER_ERROR, 0, SER_JSON, COMP_NONE).to_vec();
        let msg = "invalid request";
        f.extend_from_slice(&45000001u32.to_be_bytes());
        f.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        f.extend_from_slice(msg.as_bytes());
        assert_eq!(
            decode_server_frame(&f).unwrap(),
            ServerFrame::Error { code: 45000001, message: msg.into() }
        );
    }

    #[test]
    fn rejects_truncated() {
        let mut f = server_response(FLAG_HAS_SEQUENCE, Some(1), "{}");
        f.truncate(f.len() - 3);
        assert!(decode_server_frame(&f).is_err());
    }
}
