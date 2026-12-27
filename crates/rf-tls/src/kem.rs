use crate::{Error, TlsKeyExchange};
use aws_lc_rs::kem as aws_kem;

pub use aws_kem::SharedSecret;

/// An ephemeral or application-stored-in-memory ML-KEM decapsulation key.
/// Only the matching public encapsulation key can be exported through this API.
pub struct DecapsulationKey(aws_kem::DecapsulationKey);

impl DecapsulationKey {
    pub fn generate(policy: TlsKeyExchange) -> Result<Self, Error> {
        aws_kem::DecapsulationKey::generate(algorithm(policy))
            .map(Self)
            .map_err(|_| Error::Kem)
    }

    /// Export the standard FIPS 203 encapsulation key bytes.
    pub fn public_key(&self) -> Result<Vec<u8>, Error> {
        let key = self.0.encapsulation_key().map_err(|_| Error::Kem)?;
        Ok(key.key_bytes().map_err(|_| Error::Kem)?.as_ref().to_vec())
    }
}

/// The FIPS 203 ciphertext to send to the recipient and the local shared secret.
/// Use the returned secret as input to a protocol KDF and authenticated encryption.
pub struct Encapsulation {
    pub ciphertext: Vec<u8>,
    pub secret: SharedSecret,
}

/// Encapsulate to an already authenticated recipient public key. A KEM alone
/// does not authenticate a peer, bind a transcript, or encrypt message bytes.
pub fn encapsulate(policy: TlsKeyExchange, recipient: &[u8]) -> Result<Encapsulation, Error> {
    let key =
        aws_kem::EncapsulationKey::new(algorithm(policy), recipient).map_err(|_| Error::Kem)?;
    let (ciphertext, secret) = key.encapsulate().map_err(|_| Error::Kem)?;
    Ok(Encapsulation {
        ciphertext: ciphertext.as_ref().to_vec(),
        secret,
    })
}

/// Recover the shared secret. Use authenticated encryption or key confirmation
/// to verify the exchange. A wrong ciphertext of the right length can yield
/// an unrelated secret as part of standard ML-KEM implicit rejection.
pub fn decapsulate(key: &DecapsulationKey, ciphertext: &[u8]) -> Result<SharedSecret, Error> {
    key.0
        .decapsulate(aws_kem::Ciphertext::from(ciphertext))
        .map_err(|_| Error::Kem)
}

fn algorithm(policy: TlsKeyExchange) -> &'static aws_kem::Algorithm<aws_kem::AlgorithmId> {
    match policy {
        TlsKeyExchange::PureMlKem768 => &aws_kem::ML_KEM_768,
        TlsKeyExchange::PureMlKem1024 => &aws_kem::ML_KEM_1024,
    }
}
