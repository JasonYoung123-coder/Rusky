//! 豆包密钥的本机保管：用 Windows DPAPI（按当前用户）加密后存成文件。
//!
//! 密钥只在 rusky 里解密使用，不会回传给 Core 或界面；别的 Windows 用户、拷到别的电脑都解不开。

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::doubao::Auth;

const FILE: &str = "voice-key.bin";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StoredKey {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key: Option<String>,
}

impl StoredKey {
    pub fn auth(&self) -> Option<Auth> {
        let clean = |s: &Option<String>| s.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if let Some(k) = clean(&self.api_key) {
            return Some(Auth::ApiKey(k));
        }
        match (clean(&self.app_key), clean(&self.access_key)) {
            (Some(app_key), Some(access_key)) => Some(Auth::Legacy { app_key, access_key }),
            _ => None,
        }
    }
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

pub fn save(data_dir: &Path, key: &StoredKey) -> Result<()> {
    if key.auth().is_none() {
        bail!("密钥为空：请填写 API Key，或同时填写 App Key 和 Access Key");
    }
    let plain = serde_json::to_vec(key)?;
    let sealed = dpapi::protect(&plain, dpapi::VOICE)?;
    std::fs::create_dir_all(data_dir).ok();
    std::fs::write(path(data_dir), sealed).context("写入密钥文件失败")
}

pub fn load(data_dir: &Path) -> Result<Option<StoredKey>> {
    let p = path(data_dir);
    if !p.exists() {
        return Ok(None);
    }
    let sealed = std::fs::read(&p)?;
    let plain = dpapi::unprotect(&sealed, dpapi::VOICE).context("密钥文件无法解密（可能来自别的电脑或别的 Windows 用户），请重新填写")?;
    Ok(Some(serde_json::from_slice(&plain)?))
}

pub fn clear(data_dir: &Path) -> Result<()> {
    let p = path(data_dir);
    if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

/// 密钥从哪来：界面里保存的优先，其次是环境变量
pub fn resolve(data_dir: &Path) -> (Option<Auth>, Option<&'static str>) {
    if let Ok(Some(k)) = load(data_dir) {
        if let Some(a) = k.auth() {
            return (Some(a), Some("stored"));
        }
    }
    let env = StoredKey {
        api_key: std::env::var("DOUBAO_API_KEY").ok(),
        app_key: std::env::var("DOUBAO_APP_KEY").ok(),
        access_key: std::env::var("DOUBAO_ACCESS_KEY").ok(),
    };
    match env.auth() {
        Some(a) => (Some(a), Some("env")),
        None => (None, None),
    }
}

// ---------------- 模型密钥（DeepSeek、OpenAI 兼容接口） ----------------

const MODEL_FILE: &str = "model-keys.bin";

/// 按服务商存的模型密钥。同样只在 rusky 里解密，不回传给 Core 或界面
pub mod model {
    use super::*;
    use std::collections::BTreeMap;

    fn file(data_dir: &Path) -> PathBuf {
        data_dir.join(MODEL_FILE)
    }

    fn all(data_dir: &Path) -> Result<BTreeMap<String, String>> {
        let p = file(data_dir);
        if !p.exists() {
            return Ok(BTreeMap::new());
        }
        let plain = dpapi::unprotect(&std::fs::read(&p)?, dpapi::MODEL).context("模型密钥文件无法解密（可能来自别的电脑或别的 Windows 用户），请重新填写")?;
        Ok(serde_json::from_slice(&plain)?)
    }

    fn write(data_dir: &Path, keys: &BTreeMap<String, String>) -> Result<()> {
        if keys.is_empty() {
            let p = file(data_dir);
            if p.exists() {
                std::fs::remove_file(p)?;
            }
            return Ok(());
        }
        let sealed = dpapi::protect(&serde_json::to_vec(keys)?, dpapi::MODEL)?;
        std::fs::create_dir_all(data_dir).ok();
        std::fs::write(file(data_dir), sealed).context("写入模型密钥文件失败")
    }

    /// 服务商名只能是小写字母、数字和连字符；密钥去掉首尾空白，不能含换行
    pub fn save(data_dir: &Path, provider: &str, key: &str) -> Result<()> {
        let key = key.trim();
        if provider.is_empty() || provider.len() > 32 || !provider.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            bail!("服务商名称不对");
        }
        if key.is_empty() || key.len() > 512 || key.chars().any(char::is_control) {
            bail!("密钥为空或格式不对");
        }
        let mut keys = all(data_dir).unwrap_or_default();
        keys.insert(provider.into(), key.into());
        write(data_dir, &keys)
    }

    pub fn load(data_dir: &Path, provider: &str) -> Option<String> {
        all(data_dir).ok()?.remove(provider)
    }

    pub fn clear(data_dir: &Path, provider: &str) -> Result<()> {
        let mut keys = all(data_dir).unwrap_or_default();
        keys.remove(provider);
        write(data_dir, &keys)
    }

    /// 哪些服务商存了密钥（只给名字，不给密钥）
    pub fn saved(data_dir: &Path) -> Vec<String> {
        all(data_dir).map(|k| k.into_keys().collect()).unwrap_or_default()
    }
}

#[cfg(windows)]
mod dpapi {
    use anyhow::{Context, Result};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

    // 附加熵：别的程序即使用同一个 Windows 账号调用 DPAPI，不带这个也解不开；两种密钥互相也解不开
    pub const VOICE: &[u8] = b"megaMaster.rusky.voice-key.v1";
    pub const MODEL: &[u8] = b"megaMaster.rusky.model-key.v1";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(out.pbData as *mut core::ffi::c_void));
        v
    }

    pub fn protect(plain: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plain);
        let entropy = blob(entropy);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).context("DPAPI 加密失败")?;
            Ok(take(out))
        }
    }

    pub fn unprotect(sealed: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
        let input = blob(sealed);
        let entropy = blob(entropy);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).context("DPAPI 解密失败")?;
            Ok(take(out))
        }
    }
}

#[cfg(not(windows))]
mod dpapi {
    pub const VOICE: &[u8] = b"";
    pub const MODEL: &[u8] = b"";
    pub fn protect(_: &[u8], _: &[u8]) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("密钥加密保存只支持 Windows")
    }
    pub fn unprotect(_: &[u8], _: &[u8]) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("密钥加密保存只支持 Windows")
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tamper() {
        let dir = std::env::temp_dir().join(format!("rusky-key-{}", uuid::Uuid::new_v4()));
        let k = StoredKey { api_key: Some("test-key-123".into()), app_key: None, access_key: None };
        save(&dir, &k).unwrap();
        let raw = std::fs::read(path(&dir)).unwrap();
        assert!(!raw.windows(12).any(|w| w == b"test-key-123"), "文件里不能有明文");
        assert_eq!(load(&dir).unwrap(), Some(k));
        let mut bad = raw.clone();
        let n = bad.len();
        bad[n - 5] ^= 0xff;
        std::fs::write(path(&dir), bad).unwrap();
        assert!(load(&dir).is_err());
        clear(&dir).unwrap();
        assert_eq!(load(&dir).unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn model_keys_are_sealed_separately_per_provider() {
        let dir = std::env::temp_dir().join(format!("rusky-model-key-{}", uuid::Uuid::new_v4()));
        model::save(&dir, "deepseek", " sk-test-model-456 ").unwrap();
        model::save(&dir, "compatible", "sk-other-789").unwrap();
        let raw = std::fs::read(dir.join(MODEL_FILE)).unwrap();
        assert!(!raw.windows(17).any(|w| w == b"sk-test-model-456"), "文件里不能有明文");
        // 语音密钥的熵解不开模型密钥
        assert!(dpapi::unprotect(&raw, dpapi::VOICE).is_err());
        assert_eq!(model::load(&dir, "deepseek").as_deref(), Some("sk-test-model-456"));
        assert_eq!(model::saved(&dir), vec!["compatible".to_string(), "deepseek".to_string()]);
        assert!(model::save(&dir, "Deep Seek", "x").is_err());
        assert!(model::save(&dir, "deepseek", "a\nb").is_err());
        model::clear(&dir, "compatible").unwrap();
        model::clear(&dir, "deepseek").unwrap();
        assert!(!dir.join(MODEL_FILE).exists());
        assert_eq!(model::load(&dir, "deepseek"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_key_rejected() {
        let dir = std::env::temp_dir();
        assert!(save(&dir, &StoredKey { api_key: Some("  ".into()), app_key: None, access_key: None }).is_err());
    }
}
