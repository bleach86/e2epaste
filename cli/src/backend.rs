//! The crypto e2ep is built on: from RustCrypto and ring (the `rust-crypto`
//! feature, the default) or from the system's OpenSSL (the `openssl`
//! feature). With both, OpenSSL is used. Both give the same results; the
//! tests below hold each to published test vectors.
//!
//! OpenSSL uses the AES and carry-less multiply instructions of CPUs that
//! have them on every architecture it supports, and is faster at P-384
//! signatures (in certificates) on CPUs without them.

#[cfg(not(any(feature = "rust-crypto", feature = "openssl")))]
compile_error!("e2ep needs the rust-crypto (default) or openssl feature");

#[cfg(feature = "openssl")]
pub use self::openssl::*;
#[cfg(all(feature = "rust-crypto", not(feature = "openssl")))]
pub use self::rust::*;

#[cfg(all(feature = "rust-crypto", not(feature = "openssl")))]
mod rust {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::Nonce;
    use hkdf::Hkdf;
    use sha2::{Digest, Sha256};

    /// Makes ring the crypto provider for rustls.
    pub fn install_tls_provider() {
        // rustls 0.23.48 deprecated this because ring has no post-quantum key
        // exchange. Paste contents are already end-to-end encrypted before
        // they reach TLS, so ring stays; aws-lc-rs would complicate the
        // static musl and Windows release builds.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    /// AES-256-GCM: a 96-bit nonce, the 128-bit tag after the ciphertext,
    /// no additional data.
    pub struct Aes256Gcm(aes_gcm::Aes256Gcm);

    impl Aes256Gcm {
        pub fn new(key: &[u8; 32]) -> Self {
            Aes256Gcm(aes_gcm::Aes256Gcm::new(key.into()))
        }

        pub fn encrypt(&self, nonce: &[u8; 12], plain: &[u8]) -> Vec<u8> {
            self.0
                .encrypt(&Nonce::from(*nonce), plain)
                .expect("AES-GCM encryption doesn't fail")
        }

        /// `None` if `encrypted` wasn't made with this key and nonce.
        pub fn decrypt(&self, nonce: &[u8; 12], encrypted: &[u8]) -> Option<Vec<u8>> {
            self.0.decrypt(&Nonce::from(*nonce), encrypted).ok()
        }
    }

    /// SHA-256 of `parts`, one after the other.
    pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        for part in parts {
            hasher.update(part);
        }
        hasher.finalize().into()
    }

    pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], rounds: u32) -> [u8; 32] {
        let mut out = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password, salt, rounds, &mut out);
        out
    }

    pub fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        Hkdf::<Sha256>::new(Some(salt), ikm)
            .expand(info, &mut out)
            .expect("32 bytes is a valid HKDF-SHA256 length");
        out
    }
}

#[cfg(feature = "openssl")]
mod openssl {
    use openssl::hash::MessageDigest;
    use openssl::md::Md;
    use openssl::pkey::Id;
    use openssl::pkey_ctx::PkeyCtx;
    use openssl::sha::Sha256;
    use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};

    const TAG_BYTES: usize = e2epaste_format::TAG_BYTES as usize;

    /// Makes OpenSSL the crypto provider for rustls, with the key exchange
    /// groups of rustls_openssl::default_provider() in its order.
    pub fn install_tls_provider() {
        use rustls::crypto::SupportedKxGroup;
        use rustls_openssl::kx_group::{SECP256R1, SECP384R1, X25519, X25519MLKEM768};
        // default_provider() checks each group by making a key with it, which
        // takes 0.35 s on a 70 MHz computer, at every start. Every OpenSSL
        // this builds with has X25519 and the NIST curves; only ML-KEM (from
        // OpenSSL 3.5, and optional) is checked, the cheapest of them.
        let mut groups: Vec<&'static dyn SupportedKxGroup> = Vec::new();
        if X25519MLKEM768.start().is_ok() {
            groups.push(X25519MLKEM768);
        }
        groups.extend([X25519, SECP256R1, SECP384R1]);
        let provider =
            rustls_openssl::custom_provider(rustls_openssl::available_cipher_suites(), groups);
        let _ = provider.install_default();
    }

    /// AES-256-GCM: a 96-bit nonce, the 128-bit tag after the ciphertext,
    /// no additional data.
    pub struct Aes256Gcm([u8; 32]);

    impl Aes256Gcm {
        pub fn new(key: &[u8; 32]) -> Self {
            Aes256Gcm(*key)
        }

        pub fn encrypt(&self, nonce: &[u8; 12], plain: &[u8]) -> Vec<u8> {
            let mut tag = [0u8; TAG_BYTES];
            let mut out = encrypt_aead(
                Cipher::aes_256_gcm(),
                &self.0,
                Some(nonce),
                &[],
                plain,
                &mut tag,
            )
            .expect("AES-GCM encryption doesn't fail");
            out.extend_from_slice(&tag);
            out
        }

        /// `None` if `encrypted` wasn't made with this key and nonce.
        pub fn decrypt(&self, nonce: &[u8; 12], encrypted: &[u8]) -> Option<Vec<u8>> {
            let split = encrypted.len().checked_sub(TAG_BYTES)?;
            let (data, tag) = encrypted.split_at(split);
            decrypt_aead(Cipher::aes_256_gcm(), &self.0, Some(nonce), &[], data, tag).ok()
        }
    }

    /// SHA-256 of `parts`, one after the other.
    pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        for part in parts {
            hasher.update(part);
        }
        hasher.finish()
    }

    pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], rounds: u32) -> [u8; 32] {
        let mut out = [0u8; 32];
        openssl::pkcs5::pbkdf2_hmac(
            password,
            salt,
            rounds as usize,
            MessageDigest::sha256(),
            &mut out,
        )
        .expect("OpenSSL's PBKDF2");
        out
    }

    pub fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8]) -> [u8; 32] {
        let derive = || -> Result<[u8; 32], openssl::error::ErrorStack> {
            let mut ctx = PkeyCtx::new_id(Id::HKDF)?;
            ctx.derive_init()?;
            ctx.set_hkdf_md(Md::sha256())?;
            ctx.set_hkdf_salt(salt)?;
            ctx.set_hkdf_key(ikm)?;
            // In one piece: some OpenSSL 3.0 to 3.3 releases join pieces
            // wrongly (openssl/openssl#23448).
            ctx.add_hkdf_info(info)?;
            let mut out = [0u8; 32];
            ctx.derive(Some(&mut out))?;
            Ok(out)
        };
        derive().expect("OpenSSL's HKDF")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        hex::decode(s.split_whitespace().collect::<String>()).unwrap()
    }

    /// FIPS 180-2, appendix B.1 ("abc"), and the empty message.
    #[test]
    fn sha256_test_vectors() {
        assert_eq!(
            sha256(&[b"a", b"bc"]).to_vec(),
            hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            sha256(&[]).to_vec(),
            hex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
    }

    /// RFC 7914, section 11 (the first 32 of its 64 bytes: PBKDF2's first
    /// block, which is all e2ep asks for).
    #[test]
    fn pbkdf2_test_vectors() {
        assert_eq!(
            pbkdf2_sha256(b"passwd", b"salt", 1).to_vec(),
            hex("55 ac 04 6e 56 e3 08 9f ec 16 91 c2 25 44 b6 05
                 f9 41 85 21 6d de 04 65 e6 8b 9d 57 c2 0d ac bc")
        );
        assert_eq!(
            pbkdf2_sha256(b"Password", b"NaCl", 80000).to_vec(),
            hex("4d dc d8 f6 0b 98 be 21 83 0c ee 5e f2 27 01 f9
                 64 1a 44 18 d0 4c 04 14 ae ff 08 87 6b 34 ab 56")
        );
    }

    /// RFC 5869, appendix A.1 (the first 32 of its 42 bytes).
    #[test]
    fn hkdf_test_vector() {
        assert_eq!(
            hkdf_sha256(
                &hex("000102030405060708090a0b0c"),
                &[0x0b; 22],
                &hex("f0f1f2f3f4f5f6f7f8f9"),
            )
            .to_vec(),
            hex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf")
        );
    }

    /// The key exchange groups install_tls_provider() names all work with
    /// this OpenSSL, and are the ones rustls_openssl::default_provider()
    /// finds by trying each, in its order.
    #[cfg(feature = "openssl")]
    #[test]
    fn tls_groups_are_the_default_providers() {
        install_tls_provider();
        let provider = rustls::crypto::CryptoProvider::get_default().unwrap();
        for group in &provider.kx_groups {
            assert!(group.start().is_ok(), "{:?}", group.name());
        }
        let names = |groups: &[&dyn rustls::crypto::SupportedKxGroup]| {
            groups.iter().map(|g| g.name()).collect::<Vec<_>>()
        };
        assert_eq!(
            names(&provider.kx_groups),
            names(&rustls_openssl::default_provider().kx_groups)
        );
    }

    /// Wycheproof's AES-GCM tests with a 256-bit key, 96-bit nonce, 128-bit
    /// tag and no additional data, as e2ep uses it; tests/vectors has where
    /// they're from.
    #[test]
    fn aes_gcm_test_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_slice(include_bytes!("../tests/vectors/aes_gcm_256.json")).unwrap();
        let tests = vectors["tests"].as_array().unwrap();
        assert!(tests.len() >= 40, "only {} test vectors", tests.len());
        for test in tests {
            let field = |name: &str| hex(test[name].as_str().unwrap());
            let id = &test["tcId"];
            let key: [u8; 32] = field("key").try_into().unwrap();
            let nonce: [u8; 12] = field("iv").try_into().unwrap();
            let encrypted = [field("ct"), field("tag")].concat();
            let cipher = Aes256Gcm::new(&key);
            match test["result"].as_str().unwrap() {
                "valid" => {
                    assert_eq!(cipher.encrypt(&nonce, &field("msg")), encrypted, "{id}");
                    assert_eq!(
                        cipher.decrypt(&nonce, &encrypted),
                        Some(field("msg")),
                        "{id}"
                    );
                }
                "invalid" => assert_eq!(cipher.decrypt(&nonce, &encrypted), None, "{id}"),
                other => panic!("test {id}: unexpected result {other}"),
            }
        }
    }

    /// Shorter than the tag, which the test vectors never are: refused, not
    /// a panic.
    #[test]
    fn aes_gcm_refuses_less_than_a_tag() {
        let cipher = Aes256Gcm::new(&[7; 32]);
        let nonce = [1; 12];
        let encrypted = cipher.encrypt(&nonce, b"");
        assert_eq!(encrypted.len(), 16);
        assert_eq!(cipher.decrypt(&nonce, &encrypted), Some(Vec::new()));
        for len in 0..16 {
            assert_eq!(cipher.decrypt(&nonce, &encrypted[..len]), None, "{len}");
        }
    }
}
