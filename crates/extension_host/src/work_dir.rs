use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use collections::HashMap;
use extension::{ExtensionManifest, managed_language_server_directory_name};
use fs::{FileLock, FileLockKind, Fs, RemoveOptions};
use futures::StreamExt as _;
use lsp::LanguageServerName;
use util::ResultExt as _;

pub(crate) const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

// Locks and deferred removal markers must survive deletion of the work directory.
fn lock_directory(work_root: &Path, id: &str) -> Result<PathBuf> {
    let mut components = Path::new(id).components();
    anyhow::ensure!(
        matches!(components.next(), Some(Component::Normal(name)) if name == id)
            && components.next().is_none()
            && !id.contains(['/', '\\', ':'])
            && !id.ends_with(['.', ' ']),
        "invalid extension id {id:?}"
    );
    Ok(work_root
        .with_file_name(".zed-extension-work-leases")
        .join(id))
}

pub(crate) async fn lock_extension_work_dir(
    fs: &dyn Fs,
    work_root: &Path,
    id: &str,
) -> Result<FileLock> {
    let locks = lock_directory(work_root, id)?;
    fs.create_dir(&locks).await?;
    fs.lock_file(&locks.join("work.lock"), FileLockKind::Shared)
        .await
}

pub(crate) async fn lock_managed_servers(
    fs: &dyn Fs,
    work_root: &Path,
    manifest: &ExtensionManifest,
) -> Result<HashMap<LanguageServerName, Arc<FileLock>>> {
    let locks = lock_directory(work_root, &manifest.id)?;
    let mut leases = HashMap::default();
    for (id, config) in &manifest.language_servers {
        if config.managed_updates
            && let Some(directory) = managed_language_server_directory_name(id)
        {
            let lease = fs
                .lock_file(
                    &locks.join(format!("{directory}.lock")),
                    FileLockKind::Shared,
                )
                .await?;
            leases.insert(id.clone(), Arc::new(lease));
        }
    }
    Ok(leases)
}

async fn plain_directory(fs: &dyn Fs, path: &Path) -> Result<bool> {
    Ok(fs
        .metadata(path)
        .await?
        .is_some_and(|metadata| metadata.is_dir && !metadata.is_symlink))
}

pub(crate) async fn request_removal(
    fs: &dyn Fs,
    work_root: &Path,
    installed_root: &Path,
    id: &str,
) -> Result<()> {
    let locks = lock_directory(work_root, id)?;
    if fs.metadata(&work_root.join(id)).await?.is_none() {
        return Ok(());
    }
    fs.create_dir(&locks).await?;
    fs.atomic_write(locks.join("remove-pending"), String::new())
        .await?;
    try_remove(fs, work_root, installed_root, id).await
}

async fn try_remove(fs: &dyn Fs, work_root: &Path, installed_root: &Path, id: &str) -> Result<()> {
    let locks = lock_directory(work_root, id)?;
    let Some(_lease) = fs
        .try_lock_file(&locks.join("work.lock"), FileLockKind::Exclusive)
        .await?
    else {
        return Ok(());
    };
    let marker = locks.join("remove-pending");
    if !fs.is_file(&marker).await {
        return Ok(());
    }
    // Never delete a work directory solely because an extension is temporarily
    // missing from the index while it is being installed or upgraded.
    if fs.metadata(&installed_root.join(id)).await?.is_some() {
        fs.remove_file(
            &marker,
            RemoveOptions {
                ignore_if_not_exists: true,
                ..Default::default()
            },
        )
        .await?;
        return Ok(());
    }
    let directory = work_root.join(id);
    if let Some(metadata) = fs.metadata(&directory).await? {
        anyhow::ensure!(
            metadata.is_dir && !metadata.is_symlink,
            "invalid extension work directory {directory:?}"
        );
        fs.remove_dir(
            &directory,
            RemoveOptions {
                recursive: true,
                ignore_if_not_exists: true,
            },
        )
        .await?;
    }
    fs.remove_file(
        &marker,
        RemoveOptions {
            ignore_if_not_exists: true,
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

fn same_directory(first: &str, second: &str) -> bool {
    // On case-insensitive volumes differently cased names may identify the same directory.
    first.eq_ignore_ascii_case(second)
}

async fn prune_removed_servers(
    fs: &Arc<dyn Fs>,
    work_root: &Path,
    installed_root: &Path,
    id: &str,
) -> Result<()> {
    let work_dir = work_root.join(id);
    let managed_dir = work_dir.join(".zed-lsp");
    let managed_root = managed_dir.join(".zed-managed-lsp");
    if !plain_directory(fs.as_ref(), &work_dir).await?
        || !plain_directory(fs.as_ref(), &managed_dir).await?
        || !plain_directory(fs.as_ref(), &managed_root).await?
    {
        return Ok(());
    }
    let locks = lock_directory(work_root, id)?;
    fs.create_dir(&locks).await?;
    let Some(_work_lease) = fs
        .try_lock_file(&locks.join("work.lock"), FileLockKind::Shared)
        .await?
    else {
        return Ok(());
    };
    let extension_dir = installed_root.join(id);
    if fs.metadata(&extension_dir).await?.is_none() {
        return Ok(());
    }
    let manifest = ExtensionManifest::load(fs.clone(), &extension_dir).await?;
    anyhow::ensure!(
        manifest.id.as_ref() == id,
        "extension manifest id does not match directory"
    );
    let retained = manifest
        .language_servers
        .iter()
        .filter_map(|(name, config)| {
            config
                .managed_updates
                .then(|| managed_language_server_directory_name(name))
                .flatten()
        })
        .collect::<Vec<_>>();
    // Recheck after taking the work lease; uninstall may have won the race.
    if !plain_directory(fs.as_ref(), &managed_root).await? {
        return Ok(());
    }
    let mut entries = fs.read_dir(&managed_root).await?;
    while let Some(entry) = entries.next().await {
        let path = entry?;
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(server) = name.strip_prefix("server-") else {
            continue;
        };
        if managed_language_server_directory_name(&LanguageServerName(server.into())).as_deref()
            != Some(name)
            || retained
                .iter()
                .any(|retained| same_directory(retained, name))
            || !plain_directory(fs.as_ref(), &path).await?
        {
            continue;
        }
        let Some(_server_lease) = fs
            .try_lock_file(&locks.join(format!("{name}.lock")), FileLockKind::Exclusive)
            .await?
        else {
            continue;
        };
        // The manifest could have changed while obtaining the lease. An older
        // loaded WASM instance also holds this server's shared lease.
        let manifest = ExtensionManifest::load(fs.clone(), &extension_dir).await?;
        if manifest.language_servers.iter().any(|(id, config)| {
            config.managed_updates
                && managed_language_server_directory_name(id)
                    .is_some_and(|directory| same_directory(&directory, name))
        }) {
            continue;
        }
        fs.remove_dir(
            &path,
            RemoveOptions {
                recursive: true,
                ignore_if_not_exists: true,
            },
        )
        .await
        .log_err();
    }
    Ok(())
}

pub(crate) async fn sweep(fs: &Arc<dyn Fs>, work_root: &Path, installed_root: &Path) -> Result<()> {
    let locks_root = work_root.with_file_name(".zed-extension-work-leases");
    if plain_directory(fs.as_ref(), &locks_root).await? {
        let mut entries = fs.read_dir(&locks_root).await?;
        while let Some(entry) = entries.next().await {
            let path = entry?;
            if let Some(id) = path.file_name().and_then(|id| id.to_str())
                && plain_directory(fs.as_ref(), &path).await?
                && fs.is_file(&path.join("remove-pending")).await
            {
                try_remove(fs.as_ref(), work_root, installed_root, id)
                    .await
                    .log_err();
            }
        }
    }
    if plain_directory(fs.as_ref(), work_root).await? {
        let mut entries = fs.read_dir(work_root).await?;
        while let Some(entry) = entries.next().await {
            let path = entry?;
            if let Some(id) = path.file_name().and_then(|id| id.to_str()) {
                prune_removed_servers(fs, work_root, installed_root, id)
                    .await
                    .with_context(|| format!("cleaning up managed language servers for {id}"))
                    .log_err();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn test_uninstall_defers_work_dir_removal_while_leased(cx: &mut TestAppContext) {
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let work_root = Path::new(util::path!("/extensions/work"));
        let installed_root = Path::new(util::path!("/extensions/installed"));
        let work = work_root.join("example");
        fs.create_dir(&work).await.unwrap();
        let lease = lock_extension_work_dir(fs.as_ref(), work_root, "example")
            .await
            .unwrap();
        request_removal(fs.as_ref(), work_root, installed_root, "example")
            .await
            .unwrap();
        let other_lease = lock_extension_work_dir(fs.as_ref(), work_root, "example")
            .await
            .unwrap();
        sweep(&fs, work_root, installed_root).await.unwrap();
        assert!(fs.is_dir(&work).await);
        drop(lease);
        sweep(&fs, work_root, installed_root).await.unwrap();
        assert!(fs.is_dir(&work).await);
        drop(other_lease);
        sweep(&fs, work_root, installed_root).await.unwrap();
        assert!(!fs.is_dir(&work).await);
    }

    #[gpui::test]
    async fn test_reinstall_cancels_pending_work_dir_removal(cx: &mut TestAppContext) {
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let work_root = Path::new(util::path!("/extensions/work"));
        let installed_root = Path::new(util::path!("/extensions/installed"));
        let work = work_root.join("example");
        fs.create_dir(&work).await.unwrap();
        let lease = lock_extension_work_dir(fs.as_ref(), work_root, "example")
            .await
            .unwrap();
        request_removal(fs.as_ref(), work_root, installed_root, "example")
            .await
            .unwrap();
        fs.create_dir(&installed_root.join("example"))
            .await
            .unwrap();
        let new_lease = lock_extension_work_dir(fs.as_ref(), work_root, "example")
            .await
            .unwrap();
        drop(lease);
        drop(new_lease);
        sweep(&fs, work_root, installed_root).await.unwrap();
        assert!(fs.is_dir(&work).await);
        assert!(
            !fs.is_file(
                &lock_directory(work_root, "example")
                    .unwrap()
                    .join("remove-pending")
            )
            .await
        );
    }

    #[gpui::test]
    async fn test_removed_managed_server_is_collected_after_last_lease(cx: &mut TestAppContext) {
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let work_root = Path::new(util::path!("/extensions/work"));
        let installed_root = Path::new(util::path!("/extensions/installed"));
        let work = work_root.join("example");
        let managed = work.join(".zed-lsp/.zed-managed-lsp");
        let removed = managed.join("server-removed/stable/installation-1-1");
        let retained = managed.join("server-retained/stable/installation-1-1");
        let legacy = work.join("legacy");
        for path in [&removed, &retained, &legacy] {
            fs.create_dir(path).await.unwrap();
        }
        let extension_dir = installed_root.join("example");
        fs.create_dir(&extension_dir).await.unwrap();
        let manifest_path = extension_dir.join("extension.toml");
        let manifest = "id = 'example'\nname = 'Example'\nversion = '1.0.0'\nschema_version = 1\n[language_servers.retained]\nlanguages = ['Rust']\nmanaged_updates = true\n";
        fs.atomic_write(manifest_path.clone(), format!("{manifest}\n[language_servers.removed]\nlanguages = ['Rust']\nmanaged_updates = true\n")).await.unwrap();
        let old_manifest = ExtensionManifest::load(fs.clone(), &extension_dir)
            .await
            .unwrap();
        let work_lease = lock_extension_work_dir(fs.as_ref(), work_root, "example")
            .await
            .unwrap();
        let server_leases = lock_managed_servers(fs.as_ref(), work_root, &old_manifest)
            .await
            .unwrap();
        fs.atomic_write(manifest_path, manifest.into())
            .await
            .unwrap();
        sweep(&fs, work_root, installed_root).await.unwrap();
        assert!(fs.is_dir(&removed).await);
        drop(server_leases);
        sweep(&fs, work_root, installed_root).await.unwrap();
        assert!(!fs.is_dir(&removed).await);
        assert!(fs.is_dir(&retained).await);
        assert!(fs.is_dir(&legacy).await);
        drop(work_lease);
    }
}
