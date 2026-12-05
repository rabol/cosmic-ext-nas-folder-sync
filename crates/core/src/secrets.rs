//! Share passwords, kept in the desktop keyring (Secret Service).

use std::collections::HashMap;

use anyhow::{Context, Result};
use uuid::Uuid;

const ATTR_APP: &str = "application";
const ATTR_SHARE: &str = "share-id";
const APP: &str = "nas-folder-sync";

fn attrs(share_id: &Uuid) -> HashMap<&'static str, String> {
    HashMap::from([
        (ATTR_APP, APP.to_string()),
        (ATTR_SHARE, share_id.to_string()),
    ])
}

async fn keyring() -> Result<oo7::Keyring> {
    let keyring = oo7::Keyring::new().await.context("opening the keyring")?;
    // A locked login keyring prompts the user to unlock it.
    if keyring.is_locked().await.unwrap_or(false) {
        keyring.unlock().await.context("unlocking the keyring")?;
    }
    Ok(keyring)
}

pub async fn store_password(share_id: &Uuid, label: &str, password: &str) -> Result<()> {
    let keyring = keyring().await?;
    let attrs = attrs(share_id);
    keyring
        .create_item(&format!("NAS Folder Sync: {label}"), &attrs, password, true)
        .await
        .context("saving password to the keyring")?;
    Ok(())
}

pub async fn get_password(share_id: &Uuid) -> Result<Option<String>> {
    let keyring = keyring().await?;
    let items = keyring
        .search_items(&attrs(share_id))
        .await
        .context("searching the keyring")?;
    let Some(item) = items.first() else {
        return Ok(None);
    };
    if item.is_locked().await.unwrap_or(false) {
        item.unlock().await?;
    }
    let secret = item.secret().await.context("reading password")?;
    Ok(Some(
        String::from_utf8_lossy(secret.as_bytes()).into_owned(),
    ))
}

pub async fn delete_password(share_id: &Uuid) -> Result<()> {
    let keyring = keyring().await?;
    keyring.delete(&attrs(share_id)).await?;
    Ok(())
}
