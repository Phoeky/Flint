//! Only the opaque store record is committed with the provider settings.
use super::{
    ApiKey, DesktopCommand, DesktopSettings, History, ProviderConfig, Result, endpoint, rejected,
    unavailable,
};

#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod native;

trait CredentialStore {
    fn protect(&self, binding: &[u8], value: &str) -> Result<Vec<u8>>;
    fn open(&self, binding: &[u8], record: &[u8]) -> Result<ApiKey>;
    // DPAPI has no external item to remove.
    fn forget(&self, _binding: &[u8], _record: &[u8]) -> Result<()> {
        Ok(())
    }
}

// Keep the original bytes so existing records remain bound to exactly the
// same provider, protocol and normalized destination after an upgrade.
fn binding(provider: &ProviderConfig) -> Result<Vec<u8>> {
    serde_json::to_vec(&("Flint", &provider.id, provider.format, endpoint(provider)?))
        .map_err(unavailable)
}

pub(super) struct Previous {
    binding: Vec<u8>,
    record: Vec<u8>,
}

pub(super) fn previous(
    db: &History,
    settings: &DesktopSettings,
    command: &DesktopCommand,
) -> Result<Option<Previous>> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Ok(None);
    }
    let id = match command {
        DesktopCommand::SaveProvider {
            provider,
            credential: Some(_),
        } => &provider.id,
        DesktopCommand::RemoveProvider { provider_id } => provider_id,
        _ => return Ok(None),
    };
    let Some(old) = settings.providers.iter().find(|p| &p.id == id) else {
        return Ok(None);
    };
    let binding = binding(old)?;
    Ok(db
        .protected_key(id)
        .map_err(unavailable)?
        .map(|record| Previous { binding, record }))
}

pub(super) fn save(
    db: &mut History,
    settings: &DesktopSettings,
    rotation: Option<(String, String)>,
    previous: Option<Previous>,
) -> Result<()> {
    persist(
        &store(),
        previous,
        rotation
            .map(|(id, value)| {
                let provider = super::provider_for(settings, &id)?;
                Ok((id, binding(provider)?, value))
            })
            .transpose()?,
        |record| {
            db.save_desktop_settings(settings, record)
                .map_err(unavailable)
        },
    )
}

fn persist(
    store: &impl CredentialStore,
    previous: Option<Previous>,
    rotation: Option<(String, Vec<u8>, String)>,
    commit: impl FnOnce(Option<(&str, &[u8])>) -> Result<()>,
) -> Result<()> {
    if let Some((id, binding, value)) = rotation {
        let record = store.protect(&binding, &value)?;
        if let Err(error) = commit(Some((&id, &record))) {
            store
                .forget(&binding, &record)
                .map_err(|_| rejected("设置未保存，系统凭据清理失败"))?;
            return Err(error);
        }
    } else {
        commit(None)?;
    }
    if let Some(old) = previous {
        store
            .forget(&old.binding, &old.record)
            .map_err(|_| rejected("设置已保存，旧系统凭据清理失败，请检查系统密钥库"))?;
    }
    Ok(())
}

pub(super) fn key_for(db: &History, provider: &ProviderConfig) -> Result<ApiKey> {
    let record = db
        .protected_key(&provider.id)
        .map_err(unavailable)?
        .ok_or_else(|| rejected("请重新填写厂商密钥"))?;
    store().open(&binding(provider)?, &record)
}

#[cfg(windows)]
fn store() -> Dpapi {
    Dpapi
}

#[cfg(windows)]
struct Dpapi;

#[cfg(windows)]
impl CredentialStore for Dpapi {
    fn protect(&self, binding: &[u8], value: &str) -> Result<Vec<u8>> {
        windows_dpapi::encrypt_data(value.as_bytes(), windows_dpapi::Scope::User, Some(binding))
            .map_err(unavailable)
    }

    fn open(&self, binding: &[u8], record: &[u8]) -> Result<ApiKey> {
        let bytes = windows_dpapi::decrypt_data(record, windows_dpapi::Scope::User, Some(binding))
            .map_err(|_| rejected("请重新填写厂商密钥"))?;
        Ok(ApiKey::new(String::from_utf8(bytes).map_err(unavailable)?))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use native::store;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn store() -> Unavailable {
    Unavailable("此平台尚未接入系统凭据存储")
}

#[cfg(any(not(any(windows, target_os = "macos", target_os = "linux")), test))]
struct Unavailable(&'static str);

#[cfg(any(not(any(windows, target_os = "macos", target_os = "linux")), test))]
impl CredentialStore for Unavailable {
    fn protect(&self, _: &[u8], _: &str) -> Result<Vec<u8>> {
        Err(rejected(self.0))
    }

    fn open(&self, _: &[u8], _: &[u8]) -> Result<ApiKey> {
        Err(rejected(self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_store_rejects_reads_and_writes() {
        let store = Unavailable("unavailable");
        assert!(store.protect(b"provider", "test").is_err());
        assert!(store.open(b"provider", b"test").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn current_user_can_open_existing_bound_records_only_for_the_original_provider() {
        use flint_protocol::ByokFormat;
        let mut provider = ProviderConfig {
            id: "first".into(),
            name: "test".into(),
            format: ByokFormat::OpenAiCompatible,
            base_url: "http://127.0.0.1:1234/v1".into(),
            enabled: true,
        };
        let original = serde_json::to_vec(&(
            "Flint",
            "first",
            provider.format,
            endpoint(&provider).expect("endpoint"),
        ))
        .expect("binding");
        let record =
            windows_dpapi::encrypt_data(b"test", windows_dpapi::Scope::User, Some(&original))
                .expect("legacy record");
        let open = |p: &ProviderConfig| store().open(&binding(p).expect("provider"), &record);
        assert!(open(&provider).is_ok());
        provider.id = "second".into();
        assert!(open(&provider).is_err());
        provider.id = "first".into();
        provider.base_url = "http://127.0.0.1:4321/v1".into();
        assert!(open(&provider).is_err());
    }
}
