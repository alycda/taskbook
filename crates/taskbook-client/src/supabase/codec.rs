//! Item <-> base64 ciphertext columns. Same AES-256-GCM scheme as the
//! tb-server backend (`taskbook_common::encryption`), so keys are portable.

use base64::Engine;
use taskbook_common::encryption::{decrypt_item, encrypt_item, EncryptedItem};
use taskbook_common::StorageItem;

use crate::error::{Result, TaskbookError};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Encrypt with a fresh random nonce; returns `(data_b64, nonce_b64)`.
pub fn encrypt(key: &[u8; 32], item: &StorageItem) -> Result<(String, String)> {
    let enc = encrypt_item(key, item)
        .map_err(|e| TaskbookError::General(format!("encryption failed: {e}")))?;
    Ok((B64.encode(&enc.data), B64.encode(&enc.nonce)))
}

pub fn decrypt(key: &[u8; 32], data_b64: &str, nonce_b64: &str) -> Result<StorageItem> {
    let data = B64
        .decode(data_b64)
        .map_err(|e| TaskbookError::General(format!("invalid base64 data: {e}")))?;
    let nonce = B64
        .decode(nonce_b64)
        .map_err(|e| TaskbookError::General(format!("invalid base64 nonce: {e}")))?;
    decrypt_item(key, &EncryptedItem { data, nonce })
        .map_err(|e| TaskbookError::General(format!("decryption failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use taskbook_common::Task;

    #[test]
    fn round_trip() {
        let key = taskbook_common::encryption::generate_key();
        let item = StorageItem::Task(Task::new(3, "x".into(), vec!["My Board".into()], 1));
        let (d, n) = encrypt(&key, &item).unwrap();
        let back = decrypt(&key, &d, &n).unwrap();
        assert_eq!(back.id(), 3);
        assert_eq!(back.description(), "x");
    }
}
