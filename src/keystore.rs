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
    let sealed = dpapi::protect(&plain)?;
    std::fs::create_dir_all(data_dir).ok();
    std::fs::write(path(data_dir), sealed).context("写入密钥文件失败")
}

pub fn load(data_dir: &Path) -> Result<Option<StoredKey>> {
    let p = path(data_dir);
    if !p.exists() {
        return Ok(None);
    }
    let sealed = std::fs::read(&p)?;
    let plain = dpapi::unprotect(&sealed).context("密钥文件无法解密（可能来自别的电脑或别的 Windows 用户），请重新填写")?;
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

#[cfg(windows)]
mod dpapi {
    use anyhow::{Context, Result};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

    // 附加熵：别的程序即使用同一个 Windows 账号调用 DPAPI，不带这个也解不开
    const ENTROPY: &[u8] = b"megaMaster.rusky.voice-key.v1";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(out.pbData as *mut core::ffi::c_void));
        v
    }

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plain);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).context("DPAPI 加密失败")?;
            Ok(take(out))
        }
    }

    pub fn unprotect(sealed: &[u8]) -> Result<Vec<u8>> {
        let input = blob(sealed);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).context("DPAPI 解密失败")?;
            Ok(take(out))
        }
    }
}

#[cfg(not(windows))]
mod dpapi {
    pub fn protect(_: &[u8]) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("密钥加密保存只支持 Windows")
    }
    pub fn unprotect(_: &[u8]) -> anyhow::Result<Vec<u8>> {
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
    fn empty_key_rejected() {
        let dir = std::env::temp_dir();
        assert!(save(&dir, &StoredKey { api_key: Some("  ".into()), app_key: None, access_key: None }).is_err());
    }
}
