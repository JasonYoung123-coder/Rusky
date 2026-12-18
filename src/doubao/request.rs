//! 连接配置、首包参数与识别结果结构

use anyhow::{bail, Result};
use serde::Deserialize;
use serde_json::{json, Value};

/// 接口地址
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Endpoint {
    /// 双向流式优化版：结果变化时才回包（推荐）
    Async,
    /// 双向流式：每发一包回一包
    Stream,
    /// 流式输入：超过 15 s 或收到最后一包才返回，准确率更高
    Nostream,
}

impl Endpoint {
    pub fn url(self) -> &'static str {
        match self {
            Endpoint::Async => "wss://openspeech.bytedance.com/api/v3/sauc/bigmodel_async",
            Endpoint::Stream => "wss://openspeech.bytedance.com/api/v3/sauc/bigmodel",
            Endpoint::Nostream => "wss://openspeech.bytedance.com/api/v3/sauc/bigmodel_nostream",
        }
    }
}

/// 鉴权方式
#[derive(Clone)]
pub enum Auth {
    /// 新版控制台：只需 X-Api-Key
    ApiKey(String),
    /// 旧版控制台：X-Api-App-Key + X-Api-Access-Key
    Legacy { app_key: String, access_key: String },
}

impl std::fmt::Debug for Auth {
    // 密钥永远不打印
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::ApiKey(_) => f.write_str("ApiKey(***)"),
            Auth::Legacy { .. } => f.write_str("Legacy(***)"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DoubaoConfig {
    pub endpoint: Endpoint,
    pub auth: Auth,
    pub resource_id: String,
}

pub const DEFAULT_RESOURCE_ID: &str = "volc.seedasr.sauc.duration";

impl DoubaoConfig {
    /// 从环境变量读取：
    /// - `DOUBAO_API_KEY`（新版控制台），或 `DOUBAO_APP_KEY` + `DOUBAO_ACCESS_KEY`（旧版控制台）
    /// - `DOUBAO_RESOURCE_ID`，默认 `volc.seedasr.sauc.duration`（2.0 小时版）
    pub fn from_env(endpoint: Endpoint) -> Result<Self> {
        let get = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let auth = if let Some(key) = get("DOUBAO_API_KEY") {
            Auth::ApiKey(key)
        } else if let (Some(app_key), Some(access_key)) = (get("DOUBAO_APP_KEY"), get("DOUBAO_ACCESS_KEY")) {
            Auth::Legacy { app_key, access_key }
        } else {
            bail!(
                "没有找到豆包语音的密钥。请设置环境变量 DOUBAO_API_KEY（新版控制台），\
                 或 DOUBAO_APP_KEY 与 DOUBAO_ACCESS_KEY（旧版控制台）"
            );
        };
        let resource_id = get("DOUBAO_RESOURCE_ID").unwrap_or_else(|| DEFAULT_RESOURCE_ID.to_string());
        Ok(Self { endpoint, auth, resource_id })
    }
}

/// 首包里可调的识别参数
#[derive(Debug, Clone)]
pub struct RequestOptions {
    /// 二遍识别（待核实：摘要称仅双向流式优化版支持）
    pub enable_nonstream: bool,
    /// 语义顺滑，去掉"嗯、那个"等口头词
    pub enable_ddc: bool,
    /// 静音多久判定一句话结束，毫秒（待核实：默认 800，最小 200）
    pub end_window_size: Option<u32>,
    /// 热词（待核实格式：request.corpus.context 为 JSON 字符串）
    pub hotwords: Vec<String>,
    /// 额外 JSON，深度合并进首包，用于验证文档里未核对的参数
    pub extra: Option<Value>,
    /// 匿名用户 ID
    pub uid: String,
}

impl Default for RequestOptions {
    fn default() -> Self {
        Self {
            enable_nonstream: true,
            enable_ddc: true,
            end_window_size: None,
            hotwords: Vec::new(),
            extra: None,
            uid: "rusky".into(),
        }
    }
}

impl RequestOptions {
    pub fn to_json(&self) -> Value {
        let mut request = json!({
            "model_name": "bigmodel",
            "enable_itn": true,
            "enable_punc": true,
            "enable_ddc": self.enable_ddc,
            "show_utterances": true,
            "result_type": "full",
            "enable_nonstream": self.enable_nonstream,
        });
        if let Some(ms) = self.end_window_size {
            request["end_window_size"] = json!(ms);
        }
        if !self.hotwords.is_empty() {
            let words: Vec<Value> = self.hotwords.iter().map(|w| json!({ "word": w })).collect();
            let context = json!({ "hotwords": words }).to_string();
            request["corpus"] = json!({ "context": context });
        }
        let mut body = json!({
            "user": { "uid": self.uid },
            "audio": { "format": "pcm", "codec": "raw", "rate": 16000, "bits": 16, "channel": 1 },
            "request": request,
        });
        if let Some(extra) = &self.extra {
            merge(&mut body, extra);
        }
        body
    }
}

/// 深度合并：`patch` 里的对象字段覆盖 `base` 中同名字段；值为 null 时删除该字段
pub fn merge(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                if v.is_null() {
                    b.remove(k);
                } else {
                    merge(b.entry(k.clone()).or_insert(Value::Null), v);
                }
            }
        }
        (b, p) => *b = p.clone(),
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Utterance {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub start_time: i64,
    #[serde(default)]
    pub end_time: i64,
    #[serde(default)]
    pub definite: bool,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct AsrResult {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub utterances: Vec<Utterance>,
}

impl AsrResult {
    /// 响应里的 `result` 可能是对象，也可能是只有一个元素的数组
    pub fn from_response(json: &Value) -> Option<Self> {
        let r = json.get("result")?;
        let r = match r {
            Value::Array(a) => a.first()?,
            other => other,
        };
        serde_json::from_value(r.clone()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_json_defaults() {
        let v = RequestOptions::default().to_json();
        assert_eq!(v["audio"]["rate"], 16000);
        assert_eq!(v["request"]["model_name"], "bigmodel");
        assert_eq!(v["request"]["enable_nonstream"], true);
        assert!(v["request"].get("corpus").is_none());
    }

    #[test]
    fn hotwords_and_extra() {
        let opts = RequestOptions {
            hotwords: vec!["Codex".into(), "megaMaster".into()],
            end_window_size: Some(600),
            extra: Some(json!({"request": {"enable_ddc": null, "show_speech_rate": true}})),
            ..Default::default()
        };
        let v = opts.to_json();
        assert_eq!(v["request"]["end_window_size"], 600);
        let ctx: Value = serde_json::from_str(v["request"]["corpus"]["context"].as_str().unwrap()).unwrap();
        assert_eq!(ctx["hotwords"][1]["word"], "megaMaster");
        assert!(v["request"].get("enable_ddc").is_none());
        assert_eq!(v["request"]["show_speech_rate"], true);
    }

    #[test]
    fn parse_result_object_and_array() {
        let obj = json!({"result": {"text": "打开设置", "utterances": [{"text": "打开设置", "definite": true}]}});
        let r = AsrResult::from_response(&obj).unwrap();
        assert_eq!(r.text, "打开设置");
        assert!(r.utterances[0].definite);
        let arr = json!({"result": [{"text": "你好"}]});
        assert_eq!(AsrResult::from_response(&arr).unwrap().text, "你好");
        assert!(AsrResult::from_response(&json!({"audio_info": {}})).is_none());
    }
}
