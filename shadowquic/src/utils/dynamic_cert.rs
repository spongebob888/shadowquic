use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use arc_swap::ArcSwap;
use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode},
};
use rustls::{
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use tracing::{Span, error, info, warn};

use crate::error::{SError, SResult};

#[derive(Clone, Debug)]
pub(crate) struct DynamicCertResolver {
    cert: Arc<ArcSwap<CertifiedKey>>,
}

impl DynamicCertResolver {
    pub(crate) fn new(
        key_path: &Path,
        cert_path: &Path,
        provider: Arc<CryptoProvider>,
    ) -> SResult<(Self, RecommendedWatcher)> {
        let key_entry = watched_file_path(key_path)?;
        let cert_entry = watched_file_path(cert_path)?;
        let initial = Self::parse_key_and_cert(&key_entry, &cert_entry, &provider)?;
        let resolver = Self {
            cert: Arc::new(ArcSwap::from_pointee(initial)),
        };
        let watcher = resolver.start_watcher(key_entry, cert_entry, provider)?;
        Ok((resolver, watcher))
    }

    fn parse_key_and_cert(
        key_path: &Path,
        cert_path: &Path,
        provider: &CryptoProvider,
    ) -> Result<CertifiedKey, SError> {
        let cert_der: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .map_err(|err| SError::RustlsError(format!("{}: {err}", cert_path.display())))?;
        if cert_der.is_empty() {
            return Err(SError::RustlsError(format!(
                "{}: no certificates found",
                cert_path.display()
            )));
        }
        let priv_key = PrivateKeyDer::from_pem_file(key_path)
            .map_err(|err| SError::RustlsError(format!("{}: {err}", key_path.display())))?;

        CertifiedKey::from_der(cert_der, priv_key, provider)
            .map_err(|err| SError::RustlsError(err.to_string()))
    }

    fn start_watcher(
        &self,
        key_entry: PathBuf,
        cert_entry: PathBuf,
        provider: Arc<CryptoProvider>,
    ) -> SResult<RecommendedWatcher> {
        let watched_paths = collect_watched_paths(&key_entry, &cert_entry);
        let watched_dirs = collect_watched_dirs(&watched_paths);

        let cert = Arc::downgrade(&self.cert);
        let reload_key = key_entry.clone();
        let reload_cert = cert_entry.clone();
        let reload_provider = provider.clone();
        let span = Span::current();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            span.in_scope(|| match res {
                Ok(event) if is_relevant_event(&event, &watched_paths) => {
                    let Some(cert) = cert.upgrade() else {
                        return;
                    };
                    reload_cert_if_changed(&cert, &reload_key, &reload_cert, &reload_provider);
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(
                        event = "security:certificate_watch_failed",
                        %err,
                        "certificate watch failed"
                    );
                }
            });
        })
        .map_err(|err| {
            SError::InvalidConfig(format!("failed to watch certificate files: {err}"))
        })?;

        for dir in watched_dirs {
            watcher
                .watch(&dir, RecursiveMode::NonRecursive)
                .map_err(|err| {
                    SError::InvalidConfig(format!(
                        "failed to watch certificate directory {}: {err}",
                        dir.display()
                    ))
                })?;
        }

        // Close any race between the initial load and watcher registration.
        reload_cert_if_changed(&self.cert, &key_entry, &cert_entry, &provider);

        Ok(watcher)
    }
}

impl ResolvesServerCert for DynamicCertResolver {
    fn resolve(&self, _client_hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        Some(self.cert.load_full())
    }
}

fn reload_cert_if_changed(
    cert: &ArcSwap<CertifiedKey>,
    key_path: &Path,
    cert_path: &Path,
    provider: &CryptoProvider,
) {
    match DynamicCertResolver::parse_key_and_cert(key_path, cert_path, provider) {
        Ok(new_cert) => {
            let current = cert.load();
            if current.cert != new_cert.cert {
                cert.store(Arc::new(new_cert));
                info!(
                    event = "security:certificate_reloaded",
                    "certificate reloaded"
                );
            }
        }
        Err(err) => {
            error!(
                event = "security:certificate_reload_failed",
                "failed to reload certificate: {}", err
            );
        }
    }
}

fn is_relevant_event(event: &Event, watched_paths: &HashSet<PathBuf>) -> bool {
    let may_modify = !event.kind.is_access()
        || matches!(
            event.kind,
            EventKind::Access(AccessKind::Close(AccessMode::Write))
        );
    if !may_modify {
        return false;
    }
    event.need_rescan() || event.paths.iter().any(|path| watched_paths.contains(path))
}

fn watched_file_path(path: &Path) -> SResult<PathBuf> {
    let normalize = || -> std::io::Result<PathBuf> {
        let absolute = std::path::absolute(path)?;
        let filename = absolute.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "certificate path must name a file",
            )
        })?;
        // Canonicalize the parent so FSEvents/inotify event paths match while
        // keeping the entry filename intact across atomic renames and symlink swaps.
        Ok(absolute.parent().unwrap().canonicalize()?.join(filename))
    };
    normalize().map_err(|err| SError::RustlsError(format!("{}: {err}", path.display())))
}

fn collect_watched_paths(key_entry: &Path, cert_entry: &Path) -> HashSet<PathBuf> {
    let mut paths = HashSet::new();
    for entry in [key_entry, cert_entry] {
        paths.insert(entry.to_path_buf());
        if let Ok(canonical) = entry.canonicalize() {
            paths.insert(canonical);
        }
        // Track Kubernetes-style symlink targets that swap an intermediate entry
        // (e.g. `tls.crt -> ..data/tls.crt`) inside the same parent directory.
        if let Ok(target) = std::fs::read_link(entry)
            && let Some(first) = target.components().next()
            && let std::path::Component::Normal(name) = first
            && let Some(parent) = entry.parent()
        {
            paths.insert(parent.join(name));
        }
    }
    paths
}

fn collect_watched_dirs(watched_paths: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    watched_paths
        .iter()
        .filter_map(|path| path.parent().map(Path::to_path_buf))
        .collect()
}
