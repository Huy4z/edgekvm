//! 本机身份：自签名证书 + 私钥，以及证书的 SHA-256 指纹。

use std::fmt;
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use kvm_proto::DeviceId;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

use crate::TransportError;

/// 证书 DER 编码的 SHA-256。双方互相把对方的指纹加入白名单即完成配对。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    pub fn of(cert: &CertificateDer<'_>) -> Self {
        Self(Sha256::digest(cert.as_ref()).into())
    }

    /// 与协议层设备主键 `DeviceId` 互转：两者都是证书 DER 的完整 32 字节 SHA-256。
    pub fn device_id(self) -> DeviceId {
        DeviceId(self.0)
    }

    pub fn from_device_id(device_id: DeviceId) -> Self {
        Self(device_id.0)
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(":")?;
            }
            write!(f, "{b:02X}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

impl FromStr for Fingerprint {
    type Err = TransportError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex: String = s.chars().filter(|c| !matches!(c, ':' | ' ' | '-')).collect();
        let bad = || TransportError::BadFingerprint(s.to_string());
        if hex.len() != 64 || !hex.is_ascii() {
            return Err(bad());
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
        }
        Ok(Self(out))
    }
}

pub struct Identity {
    pub cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    pub fingerprint: Fingerprint,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self { cert: self.cert.clone(), key: self.key.clone_key(), fingerprint: self.fingerprint }
    }
}

const CERT_FILE: &str = "cert.pem";
const KEY_FILE: &str = "key.pem";

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

fn create_private_key_file(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new().write(true).create(true).truncate(true).open(path)
    }
}

impl Identity {
    /// 生成一个只存在于内存的新身份（测试用）。
    pub fn generate() -> Result<Self, TransportError> {
        let (cert, key, _, _) = generate_material()?;
        Ok(Self { fingerprint: Fingerprint::of(&cert), cert, key })
    }

    /// 从目录加载；不存在则生成并保存（目录 0700、私钥 0600）。
    pub fn load_or_generate(dir: &Path) -> Result<Self, TransportError> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        if cert_path.exists() && key_path.exists() {
            let pem_err = |p: &Path, e: rustls::pki_types::pem::Error| TransportError::Pem {
                path: p.display().to_string(),
                reason: e.to_string(),
            };
            let cert = CertificateDer::from_pem_file(&cert_path).map_err(|e| pem_err(&cert_path, e))?;
            let key = PrivateKeyDer::from_pem_file(&key_path).map_err(|e| pem_err(&key_path, e))?;
            return Ok(Self { fingerprint: Fingerprint::of(&cert), cert, key });
        }

        create_private_dir(dir)?;
        let (cert, key, key_pem, cert_pem) = generate_material()?;
        let mut kf = create_private_key_file(&key_path)?;
        kf.write_all(key_pem.as_bytes())?;
        fs::write(&cert_path, cert_pem)?;

        Ok(Self { fingerprint: Fingerprint::of(&cert), cert, key })
    }

    pub(crate) fn key(&self) -> PrivateKeyDer<'static> {
        self.key.clone_key()
    }
}

/// 生成长期有效的自签名证书：有效期 15 年，避免短期证书到期导致全体设备失联。
fn generate_material() -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>, String, String), TransportError> {
    let (year, month, day) = current_utc_ymd();
    let mut params = rcgen::CertificateParams::new(vec!["edgekvm".to_string()])?;
    params.not_before = rcgen::date_time_ymd(year, month, day);
    params.not_after = rcgen::date_time_ymd(year + 15, month, day);
    let signing_key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&signing_key)?;
    let cert_der = cert.der().clone();
    let cert_pem = cert.pem();
    let key_pem = signing_key.serialize_pem();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
    Ok((cert_der, key, key_pem, cert_pem))
}

fn current_utc_ymd() -> (i32, u8, u8) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year as i32, month as u8, day as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_roundtrip_and_lenient_parsing() {
        let id = Identity::generate().unwrap();
        let s = id.fingerprint.to_string();
        assert_eq!(s.len(), 32 * 3 - 1);
        assert_eq!(s.parse::<Fingerprint>().unwrap(), id.fingerprint);
        let compact = s.replace(':', "").to_lowercase();
        assert_eq!(compact.parse::<Fingerprint>().unwrap(), id.fingerprint);
        assert!("abcd".parse::<Fingerprint>().is_err());
        assert!("zz".repeat(32).parse::<Fingerprint>().is_err());
    }

    #[test]
    fn persisted_identity_is_stable_and_key_is_private() {
        let dir = std::env::temp_dir().join(format!("edgekvm-id-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let a = Identity::load_or_generate(&dir).unwrap();
        let b = Identity::load_or_generate(&dir).unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(KEY_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
