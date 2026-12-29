# rf-encryption

Encrypt application strings and bytes with AES-256-GCM. Store the generated
base64 key in the application's secret configuration and share it across the
replicas that read the same data.

```rust
use rf_encryption::{Cipher, Encryptor, KeyRing};

let primary = Encryptor::generate_key();
let keys = KeyRing::new(&primary, &[])?;
let ciphertext = keys.encrypt("secret value")?;
assert_eq!(keys.decrypt(&ciphertext)?, "secret value");
# Ok::<(), rf_encryption::EncryptionError>(())
```

`KeyRing` writes with the primary key and reads with the primary or a previous
key. Deploy both keys to every replica before switching the primary. Retain
the previous key until its ciphertext has expired or been re-encrypted. Use
`encrypt_bytes` and `decrypt_bytes` for binary data.

To exchange strings with Laravel, select `Cipher::LaravelAes256Cbc`
for Laravel's default AES-256-CBC configuration. Select
`Cipher::LaravelAes128Cbc`, `Cipher::LaravelAes128Gcm` or `Cipher::LaravelAes256Gcm` for those Laravel
configurations. These formats interoperate with Laravel's `encryptString`
and `decryptString`. CBC verifies the envelope MAC before decrypting.
Use `Encryptor::generate_key_for` to generate the right key size for a
new installation. `KeyRing::with_cipher` accepts Laravel-style
`base64:` keys of the same cipher, including previous keys. The default
RustForge format is compact AES-GCM. For PHP-serialized values, export
plaintext with Laravel before migrating. See the [Laravel encryption guide](https://laravel.com/docs/13.x/encryption).

`cargo test --locked -p rf-encryption` checks rotation and reads a PHP-generated
fixture. To verify real PHP decryption of Rust ciphertext, install the PHP CLI
with OpenSSL and run the ignored `php_openssl_decrypts_rust_laravel_envelope`
and `php_verifies_and_decrypts_rust_cbc_envelopes` tests.
