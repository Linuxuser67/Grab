use super::*;

#[tokio::test]
async fn init_decryption_is_idempotent_across_attempts() {
    use aws_lc_rs::cipher::{
        AES_128, EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey,
    };
    use aws_lc_rs::iv::{FixedLength, IV_LEN_128_BIT};

    let directory = tempfile::tempdir().expect("create init fixture directory");
    let init_path = directory.path().join("init-dec.bin");
    let key_path = directory.path().join("key-dec.bin");
    let key = [7_u8; 16];
    let iv = [9_u8; 16];
    let plaintext = b"init section payload, not a multiple of sixteen".to_vec();
    std::fs::write(&key_path, key).expect("write key");
    let unbound = UnboundCipherKey::new(&AES_128, &key).expect("build key");
    let encrypting = PaddedBlockEncryptingKey::cbc_pkcs7(unbound).expect("build encryptor");
    let mut buffer = plaintext.clone();
    encrypting
        .less_safe_encrypt(
            &mut buffer,
            EncryptionContext::Iv128(FixedLength::<IV_LEN_128_BIT>::from(&iv)),
        )
        .expect("encrypt fixture");
    std::fs::write(&init_path, &buffer).expect("write ciphertext init");

    for attempt in 0..2 {
        decrypt_init_file(&init_path, &key_path, &iv)
            .await
            .expect("decrypt the init");
        assert_eq!(
            std::fs::read(&init_path).expect("read init"),
            plaintext,
            "attempt {attempt} yields the same plaintext"
        );
    }
    assert!(
        std::fs::symlink_metadata(init_path.with_extension("bin.ct")).is_ok(),
        "the ciphertext is kept so retries never decrypt plaintext"
    );
}
