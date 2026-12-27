//! Two-Factor Authentication (TOTP)
//!
//! Time-based One-Time Password authentication

use qrcode::QrCode;
use rand::Rng;
use totp_rs::{Algorithm, Secret, TOTP};

/// Two-Factor Authentication Service
pub struct TwoFactorService {
    app_name: String,
}

impl TwoFactorService {
    pub fn new(app_name: String) -> Self {
        Self { app_name }
    }

    /// Generate a new TOTP secret
    pub fn generate_secret(&self) -> String {
        let mut bytes = vec![0u8; 20];
        rand::rngs::OsRng.fill(&mut bytes[..]);
        Secret::Raw(bytes).to_encoded().to_string()
    }

    /// Generate recovery codes
    pub fn generate_recovery_codes(&self, count: usize) -> Vec<String> {
        let mut codes = Vec::with_capacity(count);
        let mut rng = rand::thread_rng();

        for _ in 0..count {
            let code: String = (0..8)
                .map(|_| {
                    let digit = rng.gen_range(0..10);
                    char::from_digit(digit, 10).unwrap()
                })
                .collect();

            // Format as XXXX-XXXX
            let formatted = format!("{}-{}", &code[0..4], &code[4..8]);
            codes.push(formatted);
        }

        codes
    }

    /// Generate QR code for TOTP setup
    pub fn generate_qr_code(&self, email: &str, secret: &str) -> Result<String, String> {
        let url = self.totp(secret, email)?.get_url();
        let qr = QrCode::new(url.as_bytes()).map_err(|_| "Could not generate QR code")?;
        Ok(qr.render::<qrcode::render::svg::Color>().build())
    }

    fn totp(&self, secret: &str, account: &str) -> Result<TOTP, String> {
        let bytes = Secret::Encoded(secret.to_owned())
            .to_bytes()
            .map_err(|_| "Invalid authenticator secret")?;
        TOTP::new(
            Algorithm::SHA1,
            6,
            0,
            30,
            bytes,
            Some(self.app_name.clone()),
            account.to_owned(),
        )
        .map_err(|_| "Invalid authenticator settings".into())
    }

    /// Validate an authenticator code. Applications also need replay tracking
    /// and rate limits. The browser flow performs both in the shared database.
    pub fn verify_code(&self, secret: &str, code: &str) -> Result<bool, String> {
        Ok(self
            .matching_step(
                secret,
                code,
                time::OffsetDateTime::now_utc().unix_timestamp(),
            )?
            .is_some())
    }

    /// Permit one interval of clock skew and return the matched interval so a
    /// caller can consume it once, including across replicas.
    pub(crate) fn matching_step(
        &self,
        secret: &str,
        code: &str,
        now: i64,
    ) -> Result<Option<i64>, String> {
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(None);
        }
        let totp = self.totp(secret, "user")?;
        let step = u64::try_from(now).map_err(|_| "Invalid clock")? / totp.step;
        Ok((step.saturating_sub(1)..=step + 1)
            .rev()
            .find(|candidate| totp.check(code, candidate * totp.step))
            .map(|candidate| candidate as i64))
    }

    /// Verify a recovery code
    pub fn verify_recovery_code(&self, recovery_codes: &[String], code: &str) -> bool {
        use subtle::ConstantTimeEq;

        // Use constant-time comparison to prevent timing attacks
        recovery_codes
            .iter()
            .any(|rc| rc.as_bytes().ct_eq(code.as_bytes()).into())
    }

    /// Remove a used recovery code
    pub fn use_recovery_code(&self, recovery_codes: &mut Vec<String>, code: &str) -> bool {
        use subtle::ConstantTimeEq;

        // Use constant-time comparison to prevent timing attacks
        if let Some(pos) = recovery_codes
            .iter()
            .position(|rc| rc.as_bytes().ct_eq(code.as_bytes()).into())
        {
            recovery_codes.remove(pos);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_secret() {
        let service = TwoFactorService::new("Test App".to_string());
        let secret = service.generate_secret();
        assert_eq!(secret.len(), 32);
        assert_eq!(
            Secret::Encoded(secret.clone()).to_bytes().unwrap().len(),
            20
        );
        let registration = service.totp(&secret, "alice@example.test").unwrap();
        let from_url = TOTP::from_url(registration.get_url()).unwrap();
        let now = 1_800_000_000;
        let code = from_url.generate(now);
        let matched = service
            .matching_step(&secret, &code, now as i64)
            .unwrap()
            .unwrap();
        assert!(from_url.check(&code, matched as u64 * 30));
        assert!(service
            .verify_code(&secret, &from_url.generate_current().unwrap())
            .unwrap());
        assert!(service
            .generate_qr_code("alice@example.test", &secret)
            .unwrap()
            .contains("<svg"));
        assert!(service.verify_code("not-a-secret", &code).is_err());
        assert!(!service.verify_code(&secret, "123").unwrap());
    }

    #[test]
    fn test_generate_recovery_codes() {
        let service = TwoFactorService::new("Test App".to_string());
        let codes = service.generate_recovery_codes(10);

        assert_eq!(codes.len(), 10);
        for code in &codes {
            assert_eq!(code.len(), 9); // XXXX-XXXX
            assert!(code.contains('-'));
        }
    }

    #[test]
    fn test_recovery_code_usage() {
        let service = TwoFactorService::new("Test App".to_string());
        let mut codes = vec!["1234-5678".to_string(), "8765-4321".to_string()];

        assert!(service.verify_recovery_code(&codes, "1234-5678"));
        assert!(!service.verify_recovery_code(&codes, "9999-9999"));

        assert!(service.use_recovery_code(&mut codes, "1234-5678"));
        assert_eq!(codes.len(), 1);
        assert!(!service.use_recovery_code(&mut codes, "1234-5678"));
    }
}
