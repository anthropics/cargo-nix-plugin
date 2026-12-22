// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Look up crate metadata from the cargo registry index using `tame-index`.
//!
//! First tries the local cache (`$CARGO_HOME/registry/index/`). On cache miss,
//! falls back to fetching from the remote sparse HTTP index.

use base64::Engine;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use tame_index::index::{FileLock, SparseIndex};
use tame_index::utils::flock::LockOptions;
use tame_index::{IndexKrate, IndexVersion, KrateName};

/// `CARGO_NIX_DEBUG` set? Cached so hot paths pay an atomic load, not an
/// env lookup. `pub(crate)` only because [`debug_log!`] expands to a
/// `$crate::registry::` path so it keeps compiling if reused elsewhere.
pub(crate) fn debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("CARGO_NIX_DEBUG").is_some())
}

/// `eprintln!` gated on `CARGO_NIX_DEBUG`. Informational only — warnings
/// and errors stay on plain `eprintln!`.
macro_rules! debug_log {
    ($($arg:tt)*) => {
        if $crate::registry::debug_enabled() {
            eprintln!($($arg)*);
        }
    };
}

/// Canonical upstream crates.io sparse index URL.
pub const CRATES_IO_SPARSE_URL: &str = "sparse+https://index.crates.io/";

/// Cargo's own env var for `registries.crates-io.index` (config-env mapping,
/// see `cargo help environment-variables`). Reusing it means a shell that
/// already redirects `cargo` redirects us too.
pub const CRATES_IO_INDEX_ENV: &str = "CARGO_REGISTRIES_CRATES_IO_INDEX";

/// Decide which sparse index URL to use for crates.io packages.
///
/// Precedence (first match wins):
/// 1. Explicit override (`--index` on the prefetch CLI).
/// 2. `$CARGO_REGISTRIES_CRATES_IO_INDEX` — cargo's own override.
/// 3. `[source.crates-io] replace-with` chain in `.cargo/config.toml`
///    (discovered upward from `workspace_root`, then `$CARGO_HOME`).
/// 4. Upstream `sparse+https://index.crates.io/`.
///
/// Shared by the FFI entry point and `cargo-nix-prefetch` so both observe
/// the exact same mirror in a given environment.
pub fn resolve_crates_io_index(
    explicit: Option<&str>,
    workspace_root: &Path,
    cargo_home: &Path,
) -> String {
    use crate::cargo_config::{discover_crates_io_replacement, SourceReplacement};

    let env = |k: &str| std::env::var(k).ok();

    if let Some(url) = explicit {
        return normalize_index_url(url);
    }
    if let Some(url) = env(CRATES_IO_INDEX_ENV).filter(|s| !s.is_empty()) {
        return normalize_index_url(&url);
    }
    match discover_crates_io_replacement(workspace_root, cargo_home, &env) {
        SourceReplacement::Registry(url) => {
            debug_log!(
                "cargo-nix: using crates.io replacement from .cargo/config.toml: {}",
                redacted(&url)
            );
            normalize_index_url(&url)
        }
        SourceReplacement::Unsupported { kind } => {
            eprintln!(
                "cargo-nix: warning: .cargo/config.toml replaces crates-io with a \
                 {kind} source, which cannot serve sparse-index metadata; \
                 falling back to upstream index.crates.io"
            );
            CRATES_IO_SPARSE_URL.to_string()
        }
        // (`Broken` does not occur: crates-io's chain reports it as `None`)
        SourceReplacement::None | SourceReplacement::Broken(_) => CRATES_IO_SPARSE_URL.to_string(),
    }
}

/// How cargo's configuration replaces the registries other than crates.io.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RegistryReplacements {
    /// A registry's own index, as its `[source]` table spells it, and the
    /// normalized index URL to read instead.
    pub followed: Vec<(String, String)>,
    /// A registry's own index, likewise, and a warning that says why its
    /// replacement is ignored.
    pub ignored: Vec<(String, String)>,
}

impl RegistryReplacements {
    /// Sorts `tables` into what can be followed and what cannot.
    /// `crates_io_index` is read for a chain that ends at crates.io.
    fn new(tables: Vec<crate::cargo_config::ReplacedRegistry>, crates_io_index: &str) -> Self {
        use crate::cargo_config::slashless;
        use crate::cargo_config::SourceReplacement;

        let secret_target = "it leads to an index URL with an @ in it, so it may hold a user \
                             name or password (credentials go in .netrc)";
        let mut replacements = Self::default();
        for table in &tables {
            let same = |other: &str| slashless(other) == slashless(&table.index);
            let mut instead = "reading the index that Cargo.lock names";
            let why = match &table.with {
                _ if same(CRATES_IO_SPARSE_URL) || same(&CRATES_IO_GIT["registry+".len()..]) => {
                    instead = "reading crates.io's index as if the table were absent";
                    "its registry is crates.io's index, which only [source.crates-io] may replace"
                        .to_string()
                }
                // Neither URL is followed, so that no error or note prints a password.
                _ if may_hold_userinfo(&table.index) => {
                    "its registry URL has an @ in it, so it may hold a user name or password \
                     (credentials go in .netrc)"
                        .to_string()
                }
                SourceReplacement::Registry(url) if may_hold_userinfo(url) => {
                    secret_target.to_string()
                }
                SourceReplacement::None if may_hold_userinfo(crates_io_index) => {
                    secret_target.to_string()
                }
                SourceReplacement::Registry(url)
                    if !url.starts_with("sparse+http://")
                        && !url.starts_with("sparse+https://") =>
                {
                    "it leads to an index that is not sparse+http(s)".to_string()
                }
                SourceReplacement::Registry(url) => {
                    let pair = (table.index.clone(), normalize_index_url(url));
                    replacements.followed.push(pair);
                    continue;
                }
                SourceReplacement::None => {
                    let pair = (table.index.clone(), crates_io_index.to_string());
                    replacements.followed.push(pair);
                    continue;
                }
                SourceReplacement::Unsupported { kind } => {
                    format!("it leads to a {kind} source, which cannot serve sparse-index metadata")
                }
                SourceReplacement::Broken(chain) if chain.table == table.name => {
                    format!("it {}", chain.problem)
                }
                SourceReplacement::Broken(chain) => {
                    format!("[source.{}] {}", shown(&chain.table), chain.problem)
                }
            };
            let warning = format!(
                "ignoring the replacement of [source.{}] in cargo's configuration: {why}; {instead}",
                shown(&table.name)
            );
            replacements.ignored.push((table.index.clone(), warning));
        }
        replacements
    }

    /// The index to read in place of the Cargo.lock `source`'s own, if any.
    fn index_for(&self, source: &str) -> Option<&str> {
        let (_, instead) = self
            .followed
            .iter()
            .find(|(own, _)| same_registry(own, source))?;
        Some(instead)
    }

    /// Prints the warning of each ignored replacement whose registry is among
    /// the Cargo.lock `sources`.
    pub fn warn_ignored<'a>(&self, sources: impl Iterator<Item = &'a str> + Clone) {
        for (own, warning) in &self.ignored {
            if sources.clone().any(|source| same_registry(own, source)) {
                eprintln!("cargo-nix: warning: {warning}");
            }
        }
    }

    /// Text for an error about a package from the Cargo.lock `source`: which
    /// index stands in for it. Empty if none does.
    pub fn note_for(&self, source: Option<&str>) -> String {
        match source {
            Some(own) if self.index_for(own).is_some() => {
                format!(
                    " (read in place of '{}', by replace-with in cargo's configuration)",
                    redacted(own)
                )
            }
            _ => String::new(),
        }
    }

    /// Refuses an index entry whose checksum, `served`, is not `locked`, the
    /// lockfile's for that package. An entry read in place of the Cargo.lock
    /// `source`'s own is also refused when the lockfile gives none.
    pub fn check_checksum(
        &self,
        source: Option<&str>,
        served: &str,
        locked: Option<&str>,
    ) -> Result<(), String> {
        let note = self.note_for(source);
        match locked.filter(|c| !c.is_empty() && *c != "<none>") {
            Some(locked) if served.eq_ignore_ascii_case(locked) => Ok(()),
            None if note.is_empty() => Ok(()),
            Some(locked) if note.is_empty() => Err(format!(
                "that index, or its cache in the cargo home, has the checksum {served}, but \
                 Cargo.lock has {locked}"
            )),
            Some(locked) => Err(format!(
                "that index{note} has the checksum {served}, but Cargo.lock has {locked}: point \
                 the replace-with at an index that serves that registry's crates, or remove it"
            )),
            None => Err(format!(
                "that index{note} has the checksum {served}, but Cargo.lock has none: regenerate \
                 Cargo.lock so that it has one, or remove the replace-with"
            )),
        }
    }

    /// `error`, an error not tied to one package, with a note appended for each
    /// replacement's index URL that it mentions. crates.io's index is passed
    /// over: an error that mentions it is most likely about crates.io.
    pub fn note_in(&self, mut error: String, crates_io_index: &str) -> String {
        for (own, instead) in &self.followed {
            let shown_instead = redacted(instead);
            if instead != crates_io_index && error.contains(&shown_instead) {
                error += &format!(
                    "; note: '{shown_instead}' is read in place of '{}', \
                     by replace-with in cargo's configuration",
                    redacted(own)
                );
            }
        }
        error
    }
}

/// [`RegistryReplacements`] from the config files that
/// [`resolve_crates_io_index`] discovers, merged as cargo merges them.
pub fn resolve_registry_replacements(
    workspace_root: &Path,
    cargo_home: &Path,
    crates_io_index: &str,
) -> RegistryReplacements {
    let env = |k: &str| std::env::var(k).ok();
    let tables =
        crate::cargo_config::discover_registry_replacements(workspace_root, cargo_home, &env);
    let replacements = RegistryReplacements::new(tables, crates_io_index);
    for (own, instead) in &replacements.followed {
        debug_log!(
            "cargo-nix: using replacement from cargo's configuration for {}: {}",
            redacted(own),
            redacted(instead)
        );
    }
    replacements
}

pub(crate) const CRATES_IO_GIT: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// Map a Cargo.lock `source` string to the sparse index URL it should be
/// fetched from, redirecting crates.io through `crates_io_index` and any
/// other registry through `replaced`.
///
/// Returns `None` for non-registry sources (path/git) where no index
/// lookup is needed. Shared by the lockfile resolver and the prefetch
/// CLI so both classify sources identically.
pub fn source_to_index_url(
    source: Option<&str>,
    crates_io_index: &str,
    replaced: &RegistryReplacements,
) -> Option<String> {
    match source? {
        CRATES_IO_GIT | CRATES_IO_SPARSE_URL => Some(crates_io_index.to_string()),
        s if s.starts_with("sparse+") || s.starts_with("registry+") => Some(
            replaced
                .index_for(s)
                .map_or_else(|| normalize_index_url(s), str::to_owned),
        ),
        _ => None,
    }
}

/// Do a `[source]` table's `registry` and a Cargo.lock `source` name one
/// registry? Both must be sparse, or both git indexes (`registry+` in the
/// lockfile, bare in the table), with one URL as written, but for a trailing
/// slash. For a git index cargo also equates some other spellings; not here.
fn same_registry(table_registry: &str, lock_source: &str) -> bool {
    use crate::cargo_config::slashless;
    let lock_url = lock_source.strip_prefix("registry+").unwrap_or(lock_source);
    slashless(table_registry) == slashless(lock_url)
}

/// Might `url` hold a user name or password? Any `@` counts, wherever it stands: a password
/// can itself hold a `/`, `?` or `#`, so a value's parts cannot be told apart safely.
fn may_hold_userinfo(url: &str) -> bool {
    url.contains('@')
}

/// A `[source]` table's name as a warning prints it. A name can be a URL with a
/// user name or password before an `@`, so a name with an `@` is not quoted.
fn shown(name: &str) -> &str {
    if name.contains('@') {
        "<name hidden: it has an @, so it may hold a password>"
    } else {
        name
    }
}

/// Normalize a registry index URL to the `sparse+https://.../` form
/// tame-index expects: ensure a `sparse+` prefix and a trailing slash.
/// Accepts bare `https://` (as cargo's `[source.x] registry = ...` uses)
/// and `registry+https://` (lockfile-style) and rewrites both.
pub fn normalize_index_url(url: &str) -> String {
    let stripped = url
        .strip_prefix("sparse+")
        .or_else(|| url.strip_prefix("registry+"))
        .unwrap_or(url);
    let mut out = format!("sparse+{stripped}");
    if !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Where a login written into `url` (`https://user:password@host/`) starts
/// and ends, the `@` excluded.
///
/// It ends at the *last* `@` of the whole string, not where a URL parser
/// would end the authority, so a password that holds a `/`, `?`, `#` or `@`
/// is covered whole. It starts after cargo's `sparse+`, `registry+` or `git+`
/// marker and after a `scheme://`, if what stands there is a plain word.
fn login_span(url: &str) -> Option<std::ops::Range<usize>> {
    let at = url.rfind('@')?;
    let marker = ["sparse+", "registry+", "git+"]
        .iter()
        .find(|m| url.starts_with(**m))
        .map_or(0, |m| m.len());
    let start = match url[marker..at].find("://") {
        Some(i)
            if url[marker..marker + i]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric()) =>
        {
            marker + i + 3
        }
        _ => marker,
    };
    Some(start..at)
}

/// `url` as messages and logs show it: a login written into it is replaced by
/// `***`. A URL whose only `@` is in its path or query loses the text before
/// that `@` too, which is the safe way to be wrong. The query is hidden as
/// well, since it can hold a token, except in a git source.
pub fn redacted(url: &str) -> String {
    let shown = match login_span(url) {
        // After "?key=", the @ may be in the query, so the rest is hidden too.
        Some(login) if url[login.clone()].contains('?') && url[login.clone()].contains('=') => {
            format!("{}***", &url[..login.start])
        }
        Some(login) => format!("{}***{}", &url[..login.start], &url[login.end..]),
        None => url.to_owned(),
    };
    match shown.split_once('?') {
        Some((before, _)) if !url.starts_with("git+") => format!("{before}?***"),
        _ => shown,
    }
}

/// A registry index URL as the functions below pass it around. Formatting one
/// (`{url}`) gives its [`redacted`] form, so no message that formats the URL
/// can show a login; [`raw`](Self::raw) is for the request, the cache key and
/// the cache directory's name.
#[derive(Clone, Copy)]
struct RegistryUrl<'a>(&'a str);

impl<'a> RegistryUrl<'a> {
    fn raw(self) -> &'a str {
        self.0
    }

    /// Another module's or library's error as text, with this URL's login
    /// hidden in it. Some quote the URL they were given; some name a path in
    /// the index cache, whose directory tame-index calls after whatever
    /// precedes the URL's first `:`, which is the user of a `user:password@`.
    fn hide_login_in(self, error: impl std::fmt::Display) -> String {
        let text = error.to_string();
        let Some(login) = login_span(self.0).filter(|login| !login.is_empty()) else {
            return text;
        };
        let text = text.replace(&self.0[login.start..=login.end], "***@");
        match tame_index::utils::url_to_local_dir(self.0, true) {
            Ok(dir) => text.replace(&dir.dir_name, "***"),
            Err(_) => text,
        }
    }
}

impl std::fmt::Display for RegistryUrl<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&redacted(self.0))
    }
}

/// Compute the on-disk index directory for a given registry URL.
///
/// Cargo stores index caches under
/// `$CARGO_HOME/registry/index/<host>-<hash>/`. The hash scheme was
/// stabilised in cargo 1.85; we compute that exact path via
/// `tame_index::utils::url_to_local_dir` rather than scanning by host
/// prefix. A prefix scan would conflate distinct registries that share
/// a host (e.g. an Artifactory instance serving both a crates.io mirror
/// and an internal registry under different paths), which is worse than
/// missing a pre-1.85 cache we don't care about.
fn find_index_dir(cargo_home: &Path, url: RegistryUrl) -> Option<std::path::PathBuf> {
    let dir = tame_index::utils::url_to_local_dir(url.raw(), true).ok()?;
    let path = cargo_home.join("registry").join("index").join(dir.dir_name);
    path.is_dir().then_some(path)
}

/// Look up a crate in the registry index cache, falling back to a remote
/// sparse HTTP fetch when the local cache doesn't have it.
///
/// `cargo_home` is the path to ~/.cargo (or $CARGO_HOME).
/// `url` is the index URL, e.g. `"sparse+https://index.crates.io/"`.
/// Returns all versions of the crate. Use [`find_version`] to pick one.
pub fn lookup_crate(cargo_home: &Path, url: &str, name: &str) -> Result<IndexKrate, String> {
    lookup_crate_inner(cargo_home, RegistryUrl(url), name, |_| true)
}

/// Look up a specific version of a crate.
///
/// Like [`lookup_crate`], but treats a cached entry that lacks `version`
/// as a miss. Sparse-index entries are append-only — a cached file that
/// predates a release is *stale*, not authoritative — so cargo's own
/// `RemoteRegistry::load` re-fetches when the requested version isn't in
/// the cached summaries. Mirroring that here keeps a `cargo update` that
/// landed a newer version from hard-failing eval just because the user's
/// `~/.cargo` index cache hadn't caught up.
pub fn lookup_version(
    cargo_home: &Path,
    url: &str,
    name: &str,
    version: &str,
) -> Result<IndexVersion, String> {
    let url = RegistryUrl(url);
    let krate = lookup_crate_inner(cargo_home, url, name, |k| {
        find_version(k, version).is_some()
    })?;
    find_version(&krate, version).cloned().ok_or_else(|| {
        format!("version {version} of {name} not found in index '{url}' (after re-fetch)")
    })
}

/// Shared lookup driver. `fresh` decides whether a cached `IndexKrate`
/// is good enough to return; if it isn't, the next layer is tried, with
/// a remote fetch as the last resort.
fn lookup_crate_inner(
    cargo_home: &Path,
    url: RegistryUrl,
    name: &str,
    fresh: impl Fn(&IndexKrate) -> bool,
) -> Result<IndexKrate, String> {
    let krate_name =
        KrateName::crates_io(name).map_err(|e| format!("invalid crate name '{name}': {e}"))?;
    let lock = FileLock::unlocked();

    // Probe for a pre-existing cache dir first — covers both
    // cargo-populated `~/.cargo` and a read-only store-path cargoHome
    // pre-seeded by `cargo-nix-prefetch`.
    if let Some(krate) = cached_in_existing_dir(cargo_home, url, krate_name).filter(&fresh) {
        return Ok(krate);
    }

    // Fall back to tame-index's own cache layout + remote fetch.
    let sparse_index = index_for_url(cargo_home, url)?;
    if let Ok(Some(krate)) = sparse_index.cached_krate(krate_name, &lock) {
        if fresh(&krate) {
            return Ok(krate);
        }
    }

    // Cache miss (or stale) → fetch. No cross-process lock needed: the
    // write goes through `write_cache_atomic`, so the worst a concurrent
    // fetcher sees is "still absent" and does its own fetch. The package
    // lock is reserved for herd-collapse in the bulk prefetch path.
    fetch_one(shared_agent(), cargo_home, &sparse_index, url, name)?
        .ok_or_else(|| format!("crate '{name}' not found in remote index '{url}'"))
}

/// The `.netrc` lookup key for a request to this registry URL: the host it
/// actually connects to — the URI authority's host as the HTTP client parses
/// it, i.e. with any `user:pass@` userinfo and `:port` removed and an IPv6
/// literal's brackets dropped. e.g. `sparse+https://index.crates.io/` →
/// `index.crates.io`, `https://mirror:8081/` → `mirror`,
/// `https://[::1]:8080/` → `::1`, `https://decoy:x@mirror/` → `mirror` (not
/// `decoy`).
///
/// The key must agree with where the credentials are then sent: taking
/// everything before the first `:` would key
/// `https://internal-host:x@elsewhere/` on `internal-host` while the request
/// — and the `Authorization` header — goes to `elsewhere`.
///
/// `None` — no key, hence no credentials — for anything but `https`: a
/// plain-`http` index is fetched anonymously rather than have a password
/// sent in clear.
fn host_from_url(url: &str) -> Option<String> {
    let url = url
        .strip_prefix("sparse+")
        .or_else(|| url.strip_prefix("registry+"))
        .unwrap_or(url);
    let uri: http::Uri = url.parse().ok()?;
    if uri.scheme_str() != Some("https") {
        return None;
    }
    let host = uri.host()?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    (!host.is_empty()).then(|| host.to_owned())
}

/// Look up credentials for an `https` URL's host in ~/.netrc (or $NETRC).
/// Returns `Some((login, password))` if that host has its own `machine`
/// entry — see [`netrc_credentials_for_host`].
fn netrc_credentials_for_url(url: &str) -> Option<(String, String)> {
    let host = host_from_url(url)?;

    let netrc_path = std::env::var("NETRC")
        .ok()
        .or_else(|| std::env::var("HOME").ok().map(|h| format!("{}/.netrc", h)))?;

    let file = std::fs::File::open(&netrc_path).ok()?;
    let reader = std::io::BufReader::new(file);
    let netrc = netrc::Netrc::parse(reader).ok()?;

    netrc_credentials_for_host(&netrc, &host)
}

/// The credentials `netrc` holds for exactly `host`: its `machine` entry,
/// never the `default` one. The URL being fetched comes from the workspace
/// under evaluation (a `Cargo.lock` `source`, a `.cargo/config.toml`
/// `replace-with`), so falling back to `default` would hand that entry's
/// credentials to any host a lockfile cares to name.
fn netrc_credentials_for_host(netrc: &netrc::Netrc, host: &str) -> Option<(String, String)> {
    let machine = &netrc.hosts.iter().find(|(name, _)| name == host)?.1;
    Some((machine.login.clone(), machine.password.clone()?))
}

/// Shared HTTP agent: ureq's Agent is Arc-backed, so clones share the
/// connection pool. Sized for the prefetch thread pool — one pooled
/// connection per worker lets every thread keep-alive between requests.
///
/// `http_status_as_error` is disabled so 4xx/5xx responses come back as
/// `Ok(Response)` rather than `Err(Error::StatusCode)` — we need access
/// to the response headers (`Retry-After` in particular) to make retry
/// decisions, which ureq drops on the floor when it raises `StatusCode`.
fn shared_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        let mut cfg = ureq::Agent::config_builder()
            .max_idle_connections_per_host(PREFETCH_WORKERS)
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false);

        match custom_root_certs(|k| std::env::var_os(k)) {
            Ok(Some(roots)) => {
                cfg = cfg.tls_config(
                    ureq::tls::TlsConfig::builder()
                        .root_certs(ureq::tls::RootCerts::from(roots))
                        .build(),
                );
            }
            Ok(None) => {}
            // Cargo treats an invalid CARGO_HTTP_CAINFO as a hard error. We
            // surface it loudly but fall back to the bundled webpki roots
            // rather than poisoning the OnceLock — the common case (public
            // crates.io) still works, and the corporate-CA case will fail
            // at TLS handshake time with a more specific error anyway.
            Err(e) => eprintln!("warning: ignoring custom CA bundle: {e}"),
        }

        cfg.build().into()
    })
}

/// Load extra root CAs the same way cargo does: `CARGO_HTTP_CAINFO` (cargo's
/// `http.cainfo` env mapping) takes precedence, then `SSL_CERT_FILE` (the
/// generic OpenSSL/libcurl knob that nixpkgs' `cacert` setup-hook exports).
///
/// ureq's default `rustls` backend ships `webpki-roots` and ignores the system
/// store entirely, so without this a corporate MITM proxy or a private
/// registry signed by an internal CA is unreachable from inside the prefetch
/// sandbox even when the surrounding nix build *has* threaded the cert bundle
/// through.
///
/// Returns `Ok(None)` when neither variable is set; the caller keeps the
/// compiled-in webpki roots in that case.
fn custom_root_certs(
    var_os: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<Option<Vec<ureq::tls::Certificate<'static>>>, String> {
    // CARGO_HTTP_CAINFO is explicit user intent — if it's set but
    // unreadable, that's an error. SSL_CERT_FILE is ambient: nixpkgs'
    // stdenv points it at the sentinel `/no-cert-file.crt` inside the
    // build sandbox precisely to defeat openssl's default lookup, so a
    // missing file there must quietly mean "no custom roots", not a
    // warning on every evaluation.
    let path = match var_os("CARGO_HTTP_CAINFO").filter(|p| !p.is_empty()) {
        Some(p) => p,
        None => match var_os("SSL_CERT_FILE").filter(|p| !p.is_empty()) {
            Some(p) if Path::new(&p).exists() => p,
            _ => return Ok(None),
        },
    };

    let pem = std::fs::read(&path)
        .map_err(|e| format!("failed to read CA bundle {}: {e}", path.to_string_lossy()))?;

    let certs: Vec<_> = ureq::tls::parse_pem(&pem)
        .filter_map(|item| match item {
            Ok(ureq::tls::PemItem::Certificate(c)) => Some(Ok(c)),
            Ok(_) => None,
            Err(e) => Some(Err(format!(
                "failed to parse CA bundle {}: {e}",
                path.to_string_lossy()
            ))),
        })
        .collect::<Result<_, _>>()?;

    if certs.is_empty() {
        return Err(format!(
            "CA bundle {} contains no certificates",
            path.to_string_lossy()
        ));
    }

    Ok(Some(certs))
}

const PREFETCH_WORKERS: usize = 32;

/// Per-URL SparseIndex cache. Creating one hashes the URL and mkdirs the
/// cache path — cheap, but doing it once per fetched crate adds up when
/// the prefetch pool is hammering the same registry.
fn index_for_url(
    cargo_home: &Path,
    url: RegistryUrl,
) -> Result<std::sync::Arc<SparseIndex>, String> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    // The crate's path is appended to the URL. After a `?` or `#` it is no
    // longer part of the path, and the URL alone would choose what is requested.
    if url.raw().contains(['?', '#']) {
        return Err(format!(
            "the index URL '{url}' has a query or fragment, which is not supported \
             (credentials go in .netrc)"
        ));
    }

    type IndexCache = Mutex<HashMap<(String, String), Arc<SparseIndex>>>;
    static CACHE: OnceLock<IndexCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);

    let key = (
        cargo_home.to_string_lossy().into_owned(),
        url.raw().to_string(),
    );
    if let Some(idx) = cache.lock().unwrap().get(&key) {
        return Ok(idx.clone());
    }

    // Cargo-compatible path layout so the cache is reusable by cargo itself.
    // Pin a cargo version so tame-index doesn't exec `cargo -V` (not available
    // in the nix sandbox). 1.85+ uses the stable dir hash scheme.
    let mk_location = || tame_index::index::IndexLocation {
        url: tame_index::index::IndexUrl::from(url.raw()),
        root: tame_index::index::IndexPath::UserSpecified(tame_index::PathBuf::from(
            cargo_home.to_string_lossy().as_ref(),
        )),
        cargo_version: Some(tame_index::Version::new(1, 85, 0)),
    };

    // tame-index doesn't create the index cache dir itself. It is made with
    // create_dir_confined, so never through a symbolic link below the cargo
    // home; a directory that would need one is left unmade, and
    // write_cache_atomic then skips each entry (reported once per process).
    let (cache_dir, _url) = mk_location().into_parts().map_err(|e| {
        let e = url.hide_login_in(e);
        format!("failed to compute index path for '{url}': {e}")
    })?;
    match create_dir_confined(cargo_home, cache_dir.as_std_path()) {
        // ErrorKind::Other is the helper's own refusal (the standard library
        // never gives an error of that kind); any other mkdir error still fails
        Err(e) if e.kind() != std::io::ErrorKind::Other => {
            return Err(format!("failed to create index cache dir: {e}"));
        }
        _ => {}
    }

    let idx = Arc::new(SparseIndex::new(mk_location()).map_err(|e| {
        let e = url.hide_login_in(e);
        format!("failed to create sparse index for '{url}': {e}")
    })?);
    cache.lock().unwrap().insert(key, idx.clone());
    Ok(idx)
}

/// Internal classification of a fetch attempt's failure mode.
///
/// Drives `retry_with_backoff`: `Retryable` re-runs the closure after
/// backing off; `Permanent` aborts immediately. The `delay` on
/// `Retryable` is a server-suggested wait (parsed from `Retry-After`);
/// `None` means "use the computed exponential-backoff schedule".
enum FetchError {
    Retryable {
        msg: String,
        delay: Option<Duration>,
    },
    Permanent(String),
}

/// Issue one sparse-index HTTP GET through the shared agent and write
/// the result to tame-index's cache. Used by both the prefetch pool and
/// the serial fallback.
///
/// Wraps [`do_fetch_one`] in [`retry_with_backoff`]: transient HTTP
/// failures (5xx, 429, connection drops, parse errors from a corrupt
/// response body) are retried with full-jitter exponential backoff up to
/// `MAX_ATTEMPTS` times. `Retry-After` (seconds form for now) is honored
/// when present on 429/503 responses. Permanent failures (404, 4xx other
/// than 429, malformed input) abort immediately.
fn fetch_one(
    agent: &ureq::Agent,
    cargo_home: &Path,
    sparse_index: &SparseIndex,
    url: RegistryUrl,
    name: &str,
) -> Result<Option<IndexKrate>, String> {
    retry_with_backoff(name, || {
        do_fetch_one(agent, cargo_home, sparse_index, url, name)
    })
}

/// Index entries by `(index URL, crate name)`.
pub type Prefetched = HashMap<(String, String), IndexKrate>;

/// Single fetch attempt — no retry. The callee of [`fetch_one`].
///
/// Returns `FetchError::Retryable` for failures the retry loop should
/// re-attempt (5xx, 429, IO/timeout/TLS, corrupted body that
/// `IndexKrate::from_slice` rejects), and `FetchError::Permanent` for
/// failures that won't change on a re-fetch (404, 4xx other than 429,
/// invalid crate name, request-build errors).
fn do_fetch_one(
    agent: &ureq::Agent,
    cargo_home: &Path,
    sparse_index: &SparseIndex,
    url: RegistryUrl,
    name: &str,
) -> Result<Option<IndexKrate>, FetchError> {
    let krate_name = KrateName::crates_io(name)
        .map_err(|e| FetchError::Permanent(format!("invalid crate name '{name}': {e}")))?;

    let req = sparse_index
        .make_remote_request(krate_name, None, &FileLock::unlocked())
        .map_err(|e| {
            let e = url.hide_login_in(e);
            FetchError::Permanent(format!("failed to build request for '{name}': {e}"))
        })?;
    let (parts, _) = req.into_parts();
    let uri = parts.uri.to_string();

    let mut agent_req = agent.get(&uri);
    for (key, value) in parts.headers.iter() {
        if let Ok(v) = value.to_str() {
            agent_req = agent_req.header(key.as_str(), v);
        }
    }
    // Credentials are looked up for the URI this request goes to (not the
    // configured index URL string), so they can only ever be sent to the
    // host they were stored for.
    if let Some((user, password)) = netrc_credentials_for_url(&uri) {
        let credentials =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        agent_req = agent_req.header("authorization", &format!("Basic {credentials}"));
    }

    // shared_agent() sets http_status_as_error=false, so 4xx/5xx come back
    // as Ok(Response) — we need the headers to read Retry-After.
    let mut response = agent_req
        .call()
        .map_err(|e| classify_ureq_error(e, name, url))?;

    let status = response.status();
    if !status.is_success() {
        return Err(classify_status(
            status.as_u16(),
            response.headers(),
            name,
            url,
        ));
    }

    // ureq's read_to_vec() can surface BodyExceedsLimit, which won't change
    // on retry — give body-read errors the same Permanent/Retryable split
    // as call() errors.
    let body = response
        .body_mut()
        .read_to_vec()
        .map_err(|e| classify_ureq_error(e, name, url))?;

    // A parse failure here is the asn1-rs case from #349206 — a
    // CDN/proxy returned a truncated or otherwise malformed body. Almost
    // always transient, so retry. The parser's error is left out: it can quote
    // the body, which may have been fetched with the user's credentials.
    let krate = IndexKrate::from_slice(&body).map_err(|_| FetchError::Retryable {
        msg: format!(
            "failed to parse response for '{name}' from '{url}': its {} bytes are not an index entry",
            body.len()
        ),
        delay: None,
    })?;

    let revision = response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(|etag| format!("etag: {etag}"))
        .or_else(|| {
            response
                .headers()
                .get("last-modified")
                .and_then(|v| v.to_str().ok())
                .map(|lm| format!("last-modified: {lm}"))
        })
        .unwrap_or_else(|| "Unknown".to_owned());
    // Persist via our own writer (raw bytes + atomic rename), not
    // `parse_remote_response(…, write_cache_entry = true, …)` — see
    // [`write_cache_atomic`] / [`write_cache_bytes`] for why both matter.
    // A write failure is unfortunate but not fatal: we already have the
    // parsed krate. A write that create_dir_confined refused is reported
    // once per process, since a cargo home whose `registry` is a symlink
    // refuses every entry; any other failure is reported for each entry.
    if let Err(e) = write_cache_atomic(cargo_home, sparse_index, krate_name, &body, &revision) {
        let kind = e.kind();
        let e = url.hide_login_in(e);
        if kind != std::io::ErrorKind::Other {
            eprintln!("cargo-nix: warning: failed to cache index entry for '{name}': {e}");
        } else if !CONFINED_WRITE_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "cargo-nix: warning: registry index entries are not being cached: {e}. \
                 Resolving still works, but these entries are fetched again on every run. \
                 This warning is shown once per process."
            );
        }
    }

    Ok(Some(krate))
}

/// One unit of work for [`prefetch_index`]: fetch the index entry for
/// `name` from `url`. `version` is what the lockfile pinned — used only
/// to decide whether an existing cache entry is fresh enough to skip.
#[derive(Clone)]
pub struct PrefetchJob {
    pub url: String,
    pub name: String,
    pub version: String,
}

impl std::fmt::Debug for PrefetchJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrefetchJob")
            .field("url", &redacted(&self.url))
            .field("name", &self.name)
            .field("version", &self.version)
            .finish()
    }
}

/// Persist a sparse-index response body to tame-index's cache path via a
/// same-directory tempfile + `rename`, so concurrent readers (other
/// nix-eval-jobs workers, `cargo` itself) never observe a torn entry.
/// tame-index's own writer is `File::create` + stream, which they can.
///
/// Second half of the cross-process safety story: the `.package-cache`
/// flock around [`prefetch_index`] serializes the bulk warm-up; atomic
/// rename keeps individual writes safe when the flock is unavailable
/// (NFS, read-only fallback) or when reached via [`lookup_crate`]'s
/// single-crate fallback.
fn write_cache_atomic(
    cargo_home: &Path,
    sparse_index: &SparseIndex,
    name: KrateName<'_>,
    body: &[u8],
    revision: &str,
) -> Result<(), std::io::Error> {
    let cache_path = sparse_index.cache().cache_path(name);
    let cache_path: &Path = cache_path.as_ref();
    let (Some(dir), Some(file_name)) = (cache_path.parent(), cache_path.file_name()) else {
        return Err(std::io::Error::other("cache path has no parent"));
    };
    // Write in the directory as create_dir_confined resolved it, so the
    // tempfile and the rename below pass through no symbolic link below the
    // cargo home either; a link at the file's own name is itself replaced by
    // the rename.
    let dir = create_dir_confined(cargo_home, dir)?;
    let cache_path = dir.join(file_name);

    // Same-directory tempfile so `persist` is a rename on the same
    // filesystem. NamedTempFile cleans itself up on drop if we bail out
    // before persisting, so no `.tmp` debris on error.
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    write_cache_bytes(tmp.as_file_mut(), body, revision)?;
    // NamedTempFile defaults to mode 0600; cargo's own writer leaves
    // these umask-default. Match that so a shared CARGO_HOME stays
    // readable across UIDs.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o644));
    }
    tmp.as_file().sync_data()?;
    tmp.persist(cache_path).map_err(|e| e.error)?;
    Ok(())
}

/// Set once [`do_fetch_one`] has reported a cache write that
/// [`create_dir_confined`] refused, so the refusal is printed once per process.
static CONFINED_WRITE_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `create_dir_all(dir)` for a `dir` under `cargo_home` that never passes
/// through a symbolic link below the cargo home: the home itself is created
/// and canonicalised (so `CARGO_HOME` may be a link), then each component of
/// `dir` below it must be a plain directory, and a missing one is made.
/// A component that is a symbolic link or not a directory is refused, as is a
/// `dir` that is not under `cargo_home` or has a `..` below it: the error has
/// kind `ErrorKind::Other` and names the path. Any other I/O error is returned
/// unchanged. Returns `dir` as resolved under the canonical home, for the caller
/// to write in. A cargo home supplied by the evaluated expression can ship links;
/// the index cache must not be written where they point. The checks go by path,
/// so they hold while nothing else changes the tree during the call.
fn create_dir_confined(
    cargo_home: &Path,
    dir: &Path,
) -> Result<std::path::PathBuf, std::io::Error> {
    let refuse = |msg: String| std::io::Error::other(msg);
    let rel = dir.strip_prefix(cargo_home).map_err(|_| {
        refuse(format!(
            "{} is not under the cargo home {}",
            dir.display(),
            cargo_home.display()
        ))
    })?;
    // an empty home means the working directory: `dir` is then relative to it
    let home = if cargo_home.as_os_str().is_empty() {
        Path::new(".")
    } else {
        cargo_home
    };
    std::fs::create_dir_all(home)?;
    let home = home.canonicalize()?;
    let mut real = home.clone();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(c) => real.push(c),
            std::path::Component::CurDir => continue,
            _ => {
                return Err(refuse(format!(
                    "{} steps outside the cargo home",
                    dir.display()
                )));
            }
        }
        let judge = |meta: std::fs::Metadata| -> Result<(), std::io::Error> {
            if meta.file_type().is_symlink() {
                Err(refuse(format!(
                    "{} is a symbolic link, and below the cargo home {} the cache is written only through plain directories (replace the link with a directory, or use another cargo home, to have the entries cached)",
                    real.display(),
                    home.display()
                )))
            } else if !meta.is_dir() {
                Err(refuse(format!(
                    "{} is not a directory (remove it, or use another cargo home, to have the entries cached)",
                    real.display()
                )))
            } else {
                Ok(())
            }
        };
        match std::fs::symlink_metadata(&real) {
            Ok(meta) => judge(meta)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&real) {
                    Ok(()) => {}
                    // made since the look (another fetch thread): judge what is there
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        judge(std::fs::symlink_metadata(&real)?)?
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(real)
}

/// Serialize a sparse-index response body into cargo's `.cache` v3 format
/// (`cargo::sources::registry::index::SummariesCache`): cache version
/// byte, LE index-format u32, NUL-terminated revision, then `(semver NUL
/// json NUL)*`.
///
/// We write each version's *raw upstream JSON line* (as cargo does), not a
/// re-serialized [`IndexVersion`] (as `IndexKrate::write_cache_entry`
/// does). [`tame_index::IndexDependency`] doesn't model `registry`, so a
/// serde round-trip drops the cross-registry pointer that tells cargo
/// "this dep is on crates.io, not this alt-registry". Our resolver takes
/// sources from Cargo.lock and doesn't care, but a later `cargo build` on
/// the same `CARGO_HOME` does — and online won't recover (etag matches →
/// 304). Lines that don't parse, or whose `vers` holds a control character
/// (tame-index keeps `vers` as a plain string, and a newline or NUL in it
/// would start a line or a frame of the registry's choosing in the file), are
/// skipped; the body as a whole was already validated by
/// `IndexKrate::from_slice` before we get here.
fn write_cache_bytes<W: std::io::Write>(
    writer: &mut W,
    body: &[u8],
    revision: &str,
) -> Result<(), std::io::Error> {
    use std::io::Write;
    use tame_index::index::cache::{CURRENT_CACHE_VERSION, INDEX_V_MAX};

    let mut w = std::io::BufWriter::new(writer);
    w.write_all(&[CURRENT_CACHE_VERSION])?;
    w.write_all(&INDEX_V_MAX.to_le_bytes())?;
    w.write_all(revision.as_bytes())?;
    w.write_all(&[0])?;

    for line in body.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(iv) = serde_json::from_slice::<IndexVersion>(line) else {
            continue;
        };
        if iv.version.bytes().any(|b| b.is_ascii_control()) {
            continue;
        }
        write!(w, "{}", iv.version)?;
        w.write_all(&[0])?;
        w.write_all(line)?;
        w.write_all(&[0])?;
    }

    w.flush()
}

/// Take cargo's global `.package-cache` advisory lock exclusively for the
/// duration of a cache-mutating operation, blocking until available.
///
/// This is the same flock `cargo` itself acquires (exclusive) around index
/// and source updates, so we follow its contract: hold exclusive while
/// writing, never write under shared. That serializes us correctly against
/// a concurrent `cargo fetch` as well as other plugin instances (parallel
/// `nix-eval-jobs` workers).
///
/// `exclusive(true)` enables cargo's read-only-FS → shared fallback, and
/// tame-index already short-circuits on NFS; any remaining failure is
/// exotic enough that we degrade to [`FileLock::unlocked`] and let the
/// atomic-rename writes carry correctness on their own — only herd
/// collapse is lost.
fn acquire_package_lock(cargo_home: &Path) -> FileLock {
    // tame-index opens the lock file with O_CREAT, which would follow a
    // symlink and create a file wherever it points (a cargo home supplied by
    // the evaluated expression can contain one), and when it can neither create
    // the file nor find it (a read-only cargo home that has none) its open calls
    // itself again until the stack overflows: take no lock in either case.
    let lock_path = cargo_home.join(".package-cache");
    // the probe below needs the home to exist (tame-index makes it only after
    // its own open fails); a failure here shows up as the probe's error
    let _ = std::fs::create_dir_all(cargo_home);
    let unusable = if lock_path.is_symlink() {
        Some("it is a symlink".to_string())
    } else if lock_path.is_file() {
        None
    } else {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .err()
            .map(|e| format!("it cannot be created: {e}"))
    };
    if let Some(why) = unusable {
        eprintln!(
            "cargo-nix: warning: not taking the package lock {} ({why}); evaluations running at the same time may fetch the same index entries more than once",
            lock_path.display()
        );
        return FileLock::unlocked();
    }
    let root = tame_index::PathBuf::from(cargo_home.to_string_lossy().as_ref());
    LockOptions::cargo_package_lock(Some(root))
        .and_then(|o| {
            o.exclusive(true).lock(|_path| {
                eprintln!(
                    "cargo-nix: waiting for cargo package lock at {}",
                    lock_path.display()
                );
                None
            })
        })
        .unwrap_or_else(|e| {
            eprintln!(
                "cargo-nix: warning: failed to acquire cargo package lock \
                 ({e}); evaluations running at the same time may fetch the same index entries more than once"
            );
            FileLock::unlocked()
        })
}

/// Map a `ureq::Error` (from a transport-level call failure, before any
/// HTTP status is seen) into [`FetchError`]. With `http_status_as_error`
/// disabled, this never sees `StatusCode` — those are surfaced via
/// [`classify_status`] from the response path.
fn classify_ureq_error(e: ureq::Error, name: &str, url: RegistryUrl) -> FetchError {
    use ureq::Error::*;
    let msg = format!(
        "failed to fetch '{name}' from '{url}': {}",
        url.hide_login_in(&e)
    );
    match e {
        // Transport-level — almost always transient.
        Io(_) | Timeout(_) | Protocol(_) | ConnectionFailed | HostNotFound | Tls(_)
        | TooManyRedirects => FetchError::Retryable { msg, delay: None },
        // Local programming errors. Won't change on retry.
        BadUri(_) | Http(_) | InvalidProxyUrl | RedirectFailed | BodyExceedsLimit(_) => {
            FetchError::Permanent(msg)
        }
        // shared_agent() disables http_status_as_error, so this branch
        // never fires from the response path. Treat conservatively as
        // retryable in case a future ureq config drift re-enables it.
        StatusCode(_) => FetchError::Retryable { msg, delay: None },
        // ureq::Error is non_exhaustive — default to retryable rather
        // than turning a future variant into a hard failure.
        _ => FetchError::Retryable { msg, delay: None },
    }
}

/// Map an HTTP response status into [`FetchError`].
///
/// 5xx and 429 are retryable; on 429/503 we look for `Retry-After` and
/// pass it to the backoff loop. Other 4xx are permanent.
fn classify_status(
    status: u16,
    headers: &http::HeaderMap,
    name: &str,
    url: RegistryUrl,
) -> FetchError {
    let msg = format!("HTTP {status} fetching '{name}' from '{url}'");
    match status {
        429 | 503 => {
            let delay = parse_retry_after(headers);
            FetchError::Retryable { msg, delay }
        }
        500..=599 => FetchError::Retryable { msg, delay: None },
        404 => FetchError::Permanent(format!(
            "crate '{name}' not found in remote index '{url}' (HTTP 404)"
        )),
        // Other 4xx (400, 401, 403, ...) — permanent client/auth errors.
        400..=499 => FetchError::Permanent(msg),
        // make_remote_request() injects If-None-Match from the on-disk
        // cache; we only get here when lookup_version() already found the
        // cache useless, so a 304 is a stable "version not in registry",
        // not a transient blip.
        304 => FetchError::Permanent(format!(
            "registry has no newer index for '{name}' (HTTP 304 from '{url}'); \
             the requested version is not in '{url}'"
        )),
        // Anything else (1xx, other 3xx ureq didn't follow): conservative
        // retry, since neither side of this loop expects to see them.
        _ => FetchError::Retryable { msg, delay: None },
    }
}

/// Parse the `Retry-After` header (RFC 9110 §10.2.3) into a `Duration`.
///
/// Two valid forms:
/// - **Integer seconds** (most common from CDNs/sparse-index proxies):
///   `Retry-After: 120` → `Duration::from_secs(120)`
/// - **HTTP-date** (RFC 1123): `Retry-After: Wed, 21 Oct 2026 07:28:00 GMT`
///   → delta from `SystemTime::now()`. A date in the past returns `None`
///   so the retry loop falls back to backoff (clock skew shouldn't pin
///   the loop on a 0ms sleep).
///
/// Returns `None` if the header is missing or unparseable; the retry
/// loop falls back to its computed backoff schedule in that case.
fn parse_retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    let v = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();

    // Form 1: integer seconds.
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }

    // Form 2: HTTP-date — compute delta from now.
    // httpdate parses all three RFC-7231/9110 date formats (IMF-fixdate,
    // obsolete RFC-850, asctime).
    let when = httpdate::parse_http_date(v).ok()?;
    when.duration_since(std::time::SystemTime::now()).ok()
}

const MAX_ATTEMPTS: u32 = 5; // initial + 4 retries
const BASE_DELAY_MS: u64 = 100;
const MAX_DELAY_MS: u64 = 30_000; // cap each individual sleep at 30s
const MAX_TOTAL_MS: u64 = 60_000; // cap cumulative wait at 60s

/// Run `f` with full-jitter exponential backoff retries on
/// [`FetchError::Retryable`]; abort immediately on
/// [`FetchError::Permanent`].
///
/// Schedule: per-attempt cap = `BASE_DELAY_MS * 2^attempt` clamped to
/// `MAX_DELAY_MS`; actual sleep = uniform random in `[0, cap)` (full
/// jitter — see AWS Architecture Blog "Exponential Backoff And Jitter").
/// Server-supplied `Retry-After` overrides the computed cap when present
/// (clamped to `MAX_DELAY_MS`). The loop also gives up if cumulative
/// sleep would exceed `MAX_TOTAL_MS`, returning the last error.
fn retry_with_backoff<T>(
    name: &str,
    mut f: impl FnMut() -> Result<T, FetchError>,
) -> Result<T, String> {
    let mut total_slept = Duration::ZERO;
    let mut last_msg = String::new();
    // The budget cap can break out before MAX_ATTEMPTS calls of f().
    let mut attempts_made: u32 = 0;

    for attempt in 0..MAX_ATTEMPTS {
        attempts_made = attempt + 1;
        match f() {
            Ok(v) => return Ok(v),
            Err(FetchError::Permanent(msg)) => return Err(msg),
            Err(FetchError::Retryable { msg, delay }) => {
                last_msg = msg;
                if attempt + 1 == MAX_ATTEMPTS {
                    break; // exhausted, fall through to error
                }

                // Server-suggested delay overrides backoff (but stays
                // capped — a CDN can't pin us for an hour).
                let sleep = match delay {
                    Some(d) => d.min(Duration::from_millis(MAX_DELAY_MS)),
                    None => {
                        let cap_ms = BASE_DELAY_MS
                            .saturating_mul(1u64 << attempt)
                            .min(MAX_DELAY_MS);
                        Duration::from_millis(jitter_ms(cap_ms))
                    }
                };

                if total_slept + sleep > Duration::from_millis(MAX_TOTAL_MS) {
                    break;
                }

                debug_log!(
                    "cargo-nix: retrying '{name}' (attempt {}/{}) after {}ms: {}",
                    attempt + 2,
                    MAX_ATTEMPTS,
                    sleep.as_millis(),
                    last_msg,
                );

                std::thread::sleep(sleep);
                total_slept += sleep;
            }
        }
    }

    Err(format!(
        "{last_msg} (gave up after {attempts_made} attempts, {}ms total)",
        total_slept.as_millis()
    ))
}

/// Full-jitter helper: uniform random `u64` in `[0, max_ms)`.
///
/// `getrandom` is infallible on Linux/macOS in practice; if it ever
/// fails, return `max_ms / 2` (deterministic, never panics, avoids
/// thundering herds slightly worse than true random).
fn jitter_ms(max_ms: u64) -> u64 {
    if max_ms <= 1 {
        return 0;
    }
    let mut buf = [0u8; 8];
    if getrandom::fill(&mut buf).is_err() {
        return max_ms / 2;
    }
    u64::from_ne_bytes(buf) % max_ms
}

/// Concurrently warm the local index cache for a set of crates.
///
/// The lockfile gives us every (registry, crate-name) pair upfront — no
/// need to discover dependencies iteratively — so we can fire all
/// requests before the resolve loop starts. Each thread pulls from a
/// shared work queue and writes cache entries; errors are swallowed
/// because the serial [`lookup_crate`] path surfaces them cleanly later.
///
/// No-ops for crates already in the local cache.
///
/// Returns `Err` if **every** fetch failed. Per-crate errors are still
/// otherwise swallowed (the serial [`lookup_crate`] path reports them
/// with proper context), but a 100% failure rate almost always means
/// the index is unreachable, and letting that degrade silently produces
/// derivations whose hashes diverge from a connected build (#20).
///
/// Returns the fetched entries by `(url, name)`, so that one that could
/// not be cached is not fetched again.
pub fn prefetch_index(cargo_home: &Path, jobs: &[PrefetchJob]) -> Result<Prefetched, String> {
    use std::sync::Mutex;

    // Dedup on (url, name): two locked versions of one crate share an
    // index file, so re-fetching it satisfies both. Keep one job per
    // pair, but treat it as cached only if *every* requested version is
    // present — a single stale entry forces the re-fetch.
    let by_key = {
        let mut m: std::collections::BTreeMap<(&str, &str), Vec<&str>> = Default::default();
        for j in jobs {
            m.entry((j.url.as_str(), j.name.as_str()))
                .or_default()
                .push(j.version.as_str());
        }
        m
    };
    let filter_pending = || -> Vec<(String, String)> {
        by_key
            .iter()
            .filter(|((url, name), vers)| !vers.iter().all(|v| is_cached(cargo_home, url, name, v)))
            .map(|(&(url, name), _)| (url.to_owned(), name.to_owned()))
            .collect()
    };

    // Double-checked locking against cargo's `.package-cache` flock.
    //
    // 1. Lock-free probe. If everything is cached, don't touch the lock
    //    file at all — keeps a read-only store-path `cargoHome` working
    //    and makes warm steady-state evals contention-free. Safe because
    //    cache writes are atomic renames: a racing read sees either
    //    "absent" or "complete", never torn.
    if filter_pending().is_empty() {
        return Ok(Prefetched::new());
    }

    // 2. Acquire exclusive (blocking). With N nix-eval-jobs workers on a
    //    cold cache the first holder warms it; the rest queue here.
    let _guard = acquire_package_lock(cargo_home);

    // 3. Re-filter under the lock: whoever held it before us likely
    //    populated some or all of what we need.
    let pending = filter_pending();
    if pending.is_empty() {
        return Ok(Prefetched::new());
    }

    // Force-create all SparseIndex objects (and their cache dirs) on the
    // main thread before workers touch them, so there's no mkdir race.
    let urls: std::collections::BTreeSet<&str> = pending.iter().map(|(u, _)| u.as_str()).collect();
    for url in &urls {
        let _ = index_for_url(cargo_home, RegistryUrl(url));
    }

    let start = std::time::Instant::now();
    let total = pending.len();
    let queue = Mutex::new(pending.into_iter());
    let agent = shared_agent();
    let ok_count = std::sync::atomic::AtomicUsize::new(0);
    let last_err: Mutex<Option<String>> = Mutex::new(None);
    let fetched = Mutex::new(Prefetched::new());

    std::thread::scope(|s| {
        for _ in 0..PREFETCH_WORKERS.min(total) {
            s.spawn(|| loop {
                let Some((url, name)) = queue.lock().unwrap().next() else {
                    return;
                };
                let url = RegistryUrl(&url);
                let idx = match index_for_url(cargo_home, url) {
                    Ok(idx) => idx,
                    Err(e) => {
                        *last_err.lock().unwrap() =
                            Some(format!("failed to open index for '{url}': {e}"));
                        continue;
                    }
                };
                match fetch_one(agent, cargo_home, &idx, url, &name) {
                    Ok(krate) => {
                        ok_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if let Some(krate) = krate {
                            let key = (url.raw().to_owned(), name);
                            fetched.lock().unwrap().insert(key, krate);
                        }
                    }
                    Err(e) => {
                        *last_err.lock().unwrap() = Some(e);
                    }
                }
            });
        }
    });

    let ok = ok_count.load(std::sync::atomic::Ordering::Relaxed);
    debug_log!(
        "cargo-nix: prefetched {ok}/{total} index entries in {:.2}s",
        start.elapsed().as_secs_f64()
    );

    if ok == 0 {
        let detail = last_err
            .into_inner()
            .unwrap()
            .unwrap_or_else(|| "unknown error".to_string());
        return Err(format!(
            "all {total} registry index fetches failed — is the index reachable? \
             A [source] table's replace-with in cargo's configuration can point a registry at \
             a mirror, as can CARGO_REGISTRIES_CRATES_IO_INDEX for crates.io. \
             Last error: {detail}"
        ));
    }
    Ok(fetched.into_inner().unwrap())
}

/// Is this `(crate, version)` already in the local tame-index cache?
///
/// Read-only: probes existing index dirs via [`cached_in_existing_dir`]
/// (hostname-prefix scan), which covers both cargo-populated and
/// plugin-populated layouts. Never creates directories, so `--check`
/// stays side-effect-free and a read-only store-path `cargoHome` works.
///
/// Version-aware so a stale entry (file present but missing the version
/// the lockfile pins) is reported as a miss — same staleness semantics
/// as [`lookup_version`].
pub fn is_cached(cargo_home: &Path, url: &str, name: &str, version: &str) -> bool {
    let Ok(krate_name) = KrateName::crates_io(name) else {
        return false;
    };
    cached_in_existing_dir(cargo_home, RegistryUrl(url), krate_name)
        .is_some_and(|k| find_version(&k, version).is_some())
}

/// Probe for `name` in the pre-existing index dir for `url` under
/// `cargo_home`. Unlike [`index_for_url`] this never creates
/// directories, so it is safe against a read-only `cargoHome` from the
/// nix store.
fn cached_in_existing_dir(
    cargo_home: &Path,
    url: RegistryUrl,
    krate_name: KrateName<'_>,
) -> Option<IndexKrate> {
    let exact_path = find_index_dir(cargo_home, url)?;
    let location = tame_index::index::IndexLocation {
        url: tame_index::index::IndexUrl::from(url.raw()),
        root: tame_index::index::IndexPath::Exact(tame_index::PathBuf::from(
            exact_path.to_string_lossy().as_ref(),
        )),
        cargo_version: None,
    };
    SparseIndex::new(location)
        .ok()?
        .cached_krate(krate_name, &FileLock::unlocked())
        .ok()?
}

/// Find a specific version in an `IndexKrate`.
pub fn find_version<'a>(krate: &'a IndexKrate, version: &str) -> Option<&'a IndexVersion> {
    krate.versions.iter().find(|v| v.version == version)
}

/// Convenience: get the merged features map from an `IndexVersion`.
pub fn features_for_version(version: &IndexVersion) -> HashMap<String, Vec<String>> {
    version
        .features()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_dirs_are_confined_to_the_cargo_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cache = home.join("registry/index/x/.cache");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // plain directories are made, and the directory is returned as resolved
        let made = create_dir_confined(&home, &cache.join("ab/cd")).unwrap();
        assert!(cache.join("ab/cd").is_dir());
        assert_eq!(made, cache.join("ab/cd").canonicalize().unwrap());
        // a link below the home is refused wherever it points (out of the home, into it, or at
        // nothing), at the link and below it, and nothing is made at its target
        std::os::unix::fs::symlink(&outside, cache.join("xy")).unwrap();
        std::os::unix::fs::symlink(cache.join("ab"), cache.join("in")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("absent"), cache.join("da")).unwrap();
        for dir in ["xy", "xy/zw", "in/ef", "da/ng"] {
            let e = create_dir_confined(&home, &cache.join(dir)).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::Other, "{dir}: {e}");
            assert!(e.to_string().contains("is a symbolic link"), "{dir}: {e}");
        }
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        assert!(!cache.join("ab/ef").exists() && !tmp.path().join("absent").exists());
        // so is a file where a directory should be
        std::fs::write(cache.join("fi"), b"").unwrap();
        let e = create_dir_confined(&home, &cache.join("fi/le")).unwrap_err();
        assert!(e.to_string().contains("is not a directory"), "{e}");
        // a cargo home that does not exist yet is made
        let fresh = tmp.path().join("new");
        create_dir_confined(&fresh, &fresh.join("registry/index/y")).unwrap();
        assert!(fresh.join("registry/index/y").is_dir());
        // a cargo home that is itself a symbolic link is followed: the directory is made where
        // the link points
        let homelink = tmp.path().join("homelink");
        std::os::unix::fs::symlink(&home, &homelink).unwrap();
        let made = create_dir_confined(&homelink, &homelink.join("registry/index/x/.cache/gh/ij"))
            .unwrap();
        assert_eq!(made, cache.join("gh/ij").canonicalize().unwrap());
    }

    #[test]
    fn package_lock_is_skipped_where_it_cannot_be_made() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("ro");
        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o555)).unwrap();
        // recursed until the stack overflowed (tame-index 0.26.1) for a non-root caller
        drop(acquire_package_lock(&home));
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
        // a cargo home that does not exist yet gets made and locked as before
        drop(acquire_package_lock(&tmp.path().join("fresh")));
        assert!(tmp.path().join("fresh/.package-cache").is_file());
        let linked = tmp.path().join("lh");
        std::fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("target"), linked.join(".package-cache"))
            .unwrap();
        drop(acquire_package_lock(&linked));
        assert!(!tmp.path().join("target").exists());
    }

    #[test]
    fn cache_file_holds_no_control_characters_in_a_version() {
        let entry = |vers: &str| {
            format!(
                r#"{{"name":"k","vers":{vers},"deps":[],"cksum":"{}","features":{{}},"yanked":false}}"#,
                "0".repeat(64)
            )
        };
        let body = [
            entry(r#""1.0.0\nchosen line\n""#),
            entry(r#""1.0.2\u0000frame""#),
            entry(r#""1.0.1""#),
            entry(r#""1.0""#),
        ]
        .join("\n");
        let mut out = Vec::new();
        write_cache_bytes(&mut out, body.as_bytes(), "etag: x").unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(
            !out.contains(&b'\n') && !text.contains("chosen line") && !text.contains("frame"),
            "{text:?}"
        );
        // kept: a valid version, and a string that is not valid semver (only control
        // characters are filtered)
        assert!(
            text.contains("1.0.1\u{0}") && text.contains("\u{0}1.0\u{0}"),
            "{text:?}"
        );
    }

    fn cargo_home() -> std::path::PathBuf {
        std::path::PathBuf::from(std::env::var("CARGO_HOME").unwrap_or_else(|_| {
            format!(
                "{}/.cargo",
                std::env::var("HOME").unwrap_or_else(|_| "/root".to_string())
            )
        }))
    }

    /// The TLS path itself and the SSL_CERT_FILE sentinel handling are
    /// covered end-to-end by `tests/mirror-test.nix`; this pins the one
    /// thing that test can't see — that CARGO_HTTP_CAINFO takes precedence
    /// over SSL_CERT_FILE and, being explicit user intent, errors rather
    /// than silently falling through when unreadable.
    #[test]
    fn custom_root_certs_cainfo_precedence() {
        let err = custom_root_certs(|k| match k {
            "CARGO_HTTP_CAINFO" => Some("/nonexistent/cainfo.pem".into()),
            "SSL_CERT_FILE" => Some("/no-cert-file.crt".into()),
            _ => None,
        })
        .unwrap_err();
        assert!(err.contains("/nonexistent/cainfo.pem"), "{err}");
    }

    #[test]
    fn lookup_serde_from_cache() {
        let home = cargo_home();
        let krate = lookup_crate(&home, "sparse+https://index.crates.io/", "serde");
        let Ok(krate) = krate else {
            eprintln!("skipping: {}", krate.unwrap_err());
            return;
        };

        assert!(!krate.versions.is_empty());
        let v = find_version(&krate, "1.0.228");
        assert!(v.is_some(), "serde 1.0.228 not found in index");
        let v = v.unwrap();
        let features = features_for_version(v);
        assert!(
            features.contains_key("default"),
            "serde should have 'default' feature"
        );
        assert!(
            features.contains_key("derive"),
            "serde should have 'derive' feature"
        );
    }

    #[test]
    fn lookup_nonexistent_crate() {
        let home = cargo_home();
        let result = lookup_crate(
            &home,
            "sparse+https://index.crates.io/",
            "this-crate-definitely-does-not-exist-xyz-123",
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_source_to_index_url_follows_replacements() {
        let crates_io = "sparse+https://crates-io-mirror.example/index/";
        let mirror = "sparse+http://127.0.0.1:8080/index/";
        let replaced = RegistryReplacements {
            followed: [
                "sparse+https://registry.example/index",
                "https://git-index.example/index",
            ]
            .map(|own| (own.to_owned(), mirror.to_owned()))
            .to_vec(),
            ignored: Vec::new(),
        };
        for (source, expected) in [
            ("sparse+https://registry.example/index/", mirror),
            ("registry+https://git-index.example/index", mirror),
            // cargo counts these as other registries, so nothing replaces them
            (
                "registry+https://registry.example/index",
                "sparse+https://registry.example/index/",
            ),
            (
                "sparse+https://Registry.Example:443/index/",
                "sparse+https://Registry.Example:443/index/",
            ),
            (
                "sparse+https://registry.example/other/",
                "sparse+https://registry.example/other/",
            ),
            (CRATES_IO_SPARSE_URL, crates_io),
            (CRATES_IO_GIT, crates_io),
        ] {
            assert_eq!(
                source_to_index_url(Some(source), crates_io, &replaced).as_deref(),
                Some(expected),
                "{source}"
            );
        }
        assert_eq!(
            source_to_index_url(Some("git+https://git.example/x#abc"), crates_io, &replaced),
            None
        );
    }

    #[test]
    fn test_registry_replacements_follow_only_what_leads_to_an_index() {
        use crate::cargo_config::registry_replacements;

        let config = r#"
[source.a]
registry = "sparse+https://a.example/index/"
replace-with = "mirror"
[registries.mirror]
index = "sparse+https://mirror.example/index"
[source.b]
registry = "sparse+https://b.example/index/"
replace-with = "crates-io"
[source.c]
registry = "sparse+https://c.example/index/"
replace-with = "vendored"
[source.vendored]
directory = "vendor"
[source.d]
registry = "sparse+https://d.example/index/"
replace-with = "secret"
[registries.secret]
index = "sparse+https://user:password@mirror.example/index/"
[source.e]
registry = "sparse+https://e.example/index/"
replace-with = "https://user:password@mirror.example/index/"
[source.f]
registry = "sparse+https://f.example/index/"
replace-with = "e"
[source.g1]
registry = "sparse+https://g.example/index/"
replace-with = "mirror"
[source.g2]
registry = "sparse+https://g.example/index"
replace-with = "crates-io"
[source.h]
registry = "sparse+https://index.crates.io/"
replace-with = "mirror"
[source.i]
registry = "sparse+https://user:password@i.example/index/"
replace-with = "mirror"
[source."https://user:password@j.example/index/"]
registry = "sparse+https://j.example/index/"
replace-with = "nowhere"
[source.k]
registry = "sparse+https://k.example/index/"
replace-with = "https://user:password@j.example/index/"
[source.l]
registry = "sparse+https://l.example/index/"
replace-with = "git-index"
[registries.git-index]
index = "https://git.example/index"
"#;
        let crates_io = "sparse+https://crates-io-mirror.example/index/";
        let tables = registry_replacements(&toml::from_str(config).unwrap(), &|_| None);
        let replaced = RegistryReplacements::new(tables, crates_io);
        let pair = |own: &str, instead: &str| (own.to_owned(), instead.to_owned());
        assert_eq!(
            replaced.followed,
            [
                pair(
                    "sparse+https://a.example/index/",
                    "sparse+https://mirror.example/index/"
                ),
                pair("sparse+https://b.example/index/", crates_io),
            ]
        );
        let why: Vec<_> = replaced
            .ignored
            .iter()
            .map(|(_, warning)| {
                let why = warning
                    .strip_prefix("ignoring the replacement of ")
                    .unwrap();
                why.strip_suffix("; reading the index that Cargo.lock names")
                    .or(why.strip_suffix("; reading crates.io's index as if the table were absent"))
                    .unwrap()
            })
            .collect();
        // no URL from a key is quoted (d's, e's and i's hold a password), nor is the
        // name of the j.example table, which holds one
        assert_eq!(
            why,
            [
                "[source.c] in cargo's configuration: it leads to a directory source, which cannot serve sparse-index metadata",
                "[source.d] in cargo's configuration: it leads to an index URL with an @ in it, so it may hold a user name or password (credentials go in .netrc)",
                "[source.e] in cargo's configuration: it has a replace-with that names no [source] table and no [registries] index",
                "[source.f] in cargo's configuration: [source.e] has a replace-with that names no [source] table and no [registries] index",
                "[source.g1] in cargo's configuration: [source.g2] names the same registry, which cargo refuses",
                "[source.g2] in cargo's configuration: [source.g1] names the same registry, which cargo refuses",
                "[source.h] in cargo's configuration: its registry is crates.io's index, which only [source.crates-io] may replace",
                "[source.<name hidden: it has an @, so it may hold a password>] in cargo's configuration: it has a replace-with that names no [source] table and no [registries] index",
                "[source.i] in cargo's configuration: its registry URL has an @ in it, so it may hold a user name or password (credentials go in .netrc)",
                "[source.k] in cargo's configuration: [source.<name hidden: it has an @, so it may hold a password>] has a replace-with that names no [source] table and no [registries] index",
                "[source.l] in cargo's configuration: it leads to an index that is not sparse+http(s)",
            ]
        );

        // b's chain ends at crates.io's index, which may hold a password too
        let tables = registry_replacements(&toml::from_str(config).unwrap(), &|_| None);
        let secret = RegistryReplacements::new(tables, "sparse+https://user:password@x.example/");
        assert_eq!(secret.followed.len(), 1, "{:?}", secret.followed);
        assert!(
            secret.ignored[0].1.contains("[source.b]"),
            "{:?}",
            secret.ignored
        );

        // Errors name both URLs, for the package or the replacement that they are about.
        let a = "sparse+https://a.example/index/";
        assert_eq!(
            replaced.note_for(Some(a)),
            format!(" (read in place of '{a}', by replace-with in cargo's configuration)")
        );
        assert_eq!(replaced.note_for(Some(CRATES_IO_SPARSE_URL)), "");
        assert_eq!(
            replaced.note_in(
                format!("no x in 'sparse+https://mirror.example/index/' or '{crates_io}'"),
                crates_io
            ),
            format!(
                "no x in 'sparse+https://mirror.example/index/' or '{crates_io}'; note: \
                 'sparse+https://mirror.example/index/' is read in place of '{a}', \
                 by replace-with in cargo's configuration"
            )
        );
    }

    #[test]
    fn test_index_entry_is_checked_against_the_lockfiles_checksum() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, home) = (tmp.path().join("workspace"), tmp.path().join("home"));
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::write(workspace.join("src/lib.rs"), "").unwrap();
        std::fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nleaf = { version = \"1.0.0\", registry = \"own\" }\n",
        )
        .unwrap();
        // Both indexes' caches hold leaf 1.0.0 with a checksum of zeros, so nothing is fetched.
        let own = "sparse+https://own.example/index/";
        let mirror = "sparse+https://mirror.example/index/";
        let (zeros, ones) = ("0".repeat(64), "1".repeat(64));
        let entry = format!(
            r#"{{"name":"leaf","vers":"1.0.0","deps":[],"cksum":"{zeros}","features":{{}},"yanked":false}}"#
        );
        for url in [own, mirror] {
            let index = index_for_url(&home, RegistryUrl(url)).unwrap();
            let leaf = KrateName::crates_io("leaf").unwrap();
            write_cache_atomic(&home, &index, leaf, entry.as_bytes(), "etag: test").unwrap();
        }
        let target = serde_json::from_str(
            r#"{"name":"x86_64-unknown-linux-gnu","os":"linux","arch":"x86_64","vendor":"unknown","env":"gnu","family":["unix"],"pointer_width":"64","endian":"little","unix":true,"windows":false}"#,
        )
        .unwrap();
        let resolve = |checksum: Option<&str>, replaced: &RegistryReplacements| {
            let checksum = checksum.map_or(String::new(), |c| format!("checksum = \"{c}\"\n"));
            let lock = format!(
                "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"leaf\",\n]\n\n[[package]]\nname = \"leaf\"\nversion = \"1.0.0\"\nsource = \"{own}\"\n{checksum}"
            );
            crate::lockfile_resolve::resolve_from_lockfile(
                &workspace,
                &lock,
                &home,
                CRATES_IO_SPARSE_URL,
                replaced,
                &target,
                &[],
                false,
                &Default::default(),
                false,
            )
            .map(|_| ())
        };
        let none = RegistryReplacements::default();
        let replaced = RegistryReplacements {
            followed: vec![(own.to_owned(), mirror.to_owned())],
            ignored: Vec::new(),
        };
        assert_eq!(resolve(Some(&zeros), &replaced), Ok(()));
        let differs = resolve(Some(&ones), &replaced).unwrap_err();
        assert!(differs.contains("but Cargo.lock has 1111"), "{differs}");
        let absent = resolve(None, &replaced).unwrap_err();
        assert!(absent.contains("but Cargo.lock has none"), "{absent}");
        assert_eq!(resolve(Some(&zeros), &none), Ok(()));
        let differs = resolve(Some(&ones), &none).unwrap_err();
        assert!(differs.contains("but Cargo.lock has 1111"), "{differs}");
        assert_eq!(resolve(None, &none), Ok(()));
    }

    #[test]
    fn test_any_at_sign_may_hold_userinfo() {
        for (url, expected) in [
            ("sparse+https://user:password@mirror.example/index/", true),
            ("sparse+https://user@mirror.example/index/", true),
            ("sparse+https:\\user:password@mirror.example/index/", true),
            ("sparse+https://user:pass/word@mirror.example/index/", true),
            ("user@mirror.example:8443/index/", true),
            // no user name or password, and refused all the same
            ("sparse+https://mirror.example/a@b/", true),
            ("sparse+https://mirror.example:8443/index/", false),
        ] {
            assert_eq!(may_hold_userinfo(url), expected, "{url}");
        }
    }

    #[test]
    fn source_to_index_url_classifies() {
        let none = RegistryReplacements::default();
        let mirror = "sparse+https://mirror.example/";
        // crates.io — both lockfile spellings — redirects to the mirror.
        assert_eq!(
            source_to_index_url(
                Some("registry+https://github.com/rust-lang/crates.io-index"),
                mirror,
                &none
            ),
            Some(mirror.into())
        );
        assert_eq!(
            source_to_index_url(Some("sparse+https://index.crates.io/"), mirror, &none),
            Some(mirror.into())
        );
        // Third-party registry passes through normalized.
        assert_eq!(
            source_to_index_url(Some("registry+https://other.example/index"), mirror, &none),
            Some("sparse+https://other.example/index/".into())
        );
        assert_eq!(
            source_to_index_url(
                Some("sparse+https://index.crates.io.example/private"),
                mirror,
                &none
            ),
            Some("sparse+https://index.crates.io.example/private/".into())
        );
        assert_eq!(
            source_to_index_url(
                Some("sparse+https://registry.example/index.crates.io"),
                mirror,
                &none
            ),
            Some("sparse+https://registry.example/index.crates.io/".into())
        );
        // Non-registry sources → None.
        assert_eq!(
            source_to_index_url(Some("git+https://github.com/x/y#abc"), mirror, &none),
            None
        );
        assert_eq!(source_to_index_url(None, mirror, &none), None);
    }

    /// Regression for #20: an unreachable index must surface as an
    /// error, not silently degrade to "no features".
    #[test]
    fn prefetch_total_failure_is_an_error() {
        let tmp =
            std::env::temp_dir().join(format!("cargo-nix-prefetch-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // 0.0.0.0:1 refuses connections without leaving the sandbox.
        let bad = "sparse+http://0.0.0.0:1/".to_string();
        let jobs = vec![
            PrefetchJob {
                url: bad.clone(),
                name: "serde".into(),
                version: "1.0.228".into(),
            },
            PrefetchJob {
                url: bad.clone(),
                name: "http".into(),
                version: "1.0.0".into(),
            },
        ];
        let err = prefetch_index(&tmp, &jobs).expect_err("expected total failure");
        assert!(err.contains("all 2 registry index fetches failed"), "{err}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// No replacement whose value holds an `@` is followed. Should one be, it
    /// is printed masked all the same.
    #[test]
    fn notes_on_a_replaced_index_hide_a_login() {
        let own = "sparse+https://al:0wn/pw@own.example/index/";
        let replaced = RegistryReplacements {
            followed: vec![(
                own.to_string(),
                "sparse+http://bob:s3/cret@mirror.example/".to_string(),
            )],
            ignored: vec![],
        };
        assert_eq!(
            replaced.note_for(Some(own)),
            " (read in place of 'sparse+https://***@own.example/index/', \
             by replace-with in cargo's configuration)"
        );
        assert_eq!(
            replaced.note_in(
                "no 'leaf' in 'sparse+http://***@mirror.example/'".to_string(),
                CRATES_IO_SPARSE_URL
            ),
            "no 'leaf' in 'sparse+http://***@mirror.example/'; note: \
             'sparse+http://***@mirror.example/' is read in place of \
             'sparse+https://***@own.example/index/', by replace-with in cargo's configuration"
        );
    }

    #[test]
    fn redacted_hides_a_login() {
        for (url, shown) in [
            (CRATES_IO_SPARSE_URL, CRATES_IO_SPARSE_URL),
            (
                "sparse+https://bob:s3cret@mirror.example/index/",
                "sparse+https://***@mirror.example/index/",
            ),
            (
                "https://s3cret@mirror.example:8081/",
                "https://***@mirror.example:8081/",
            ),
            (
                "git+https://bob:s3cret@git.example/repo?branch=x#0123abcd",
                "git+https://***@git.example/repo?branch=x#0123abcd",
            ),
            // a password with characters that would end the authority
            (
                "registry+https://bob:s3/c?r#e@t@mirror.example/",
                "registry+https://***@mirror.example/",
            ),
            // no scheme, or only something that resembles one
            ("bob:s3cret@mirror.example/", "***@mirror.example/"),
            (
                "sparse+bob:s3cret@mirror.example/",
                "sparse+***@mirror.example/",
            ),
            ("bob:s3://cret@mirror.example/", "***@mirror.example/"),
            (
                "bob:s3cret@mirror.example/?next=https://x/",
                "***@mirror.example/?***",
            ),
            ("--index=https://x/?key=s3cret", "--index=https://x/?***"),
            // an `@` that is no login's: more is hidden than need be
            ("https://mirror.example/?mail=a@b", "https://***"),
        ] {
            assert_eq!(redacted(url), shown);
        }
    }

    /// The errors of the public lookups, every status class, and the libraries'
    /// errors that quote the URL, each with a login in the index URL.
    #[test]
    fn messages_hide_a_login_in_the_index_url() {
        let tmp = tempfile::tempdir().unwrap();
        // 0.0.0.0:1 refuses connections without leaving the sandbox.
        let raw = "sparse+http://bob:s3cret@0.0.0.0:1/";
        let url = RegistryUrl(raw);
        let job = PrefetchJob {
            url: raw.into(),
            name: "serde".into(),
            version: "1.0.228".into(),
        };
        let text = |e| match e {
            FetchError::Retryable { msg, .. } | FetchError::Permanent(msg) => msg,
        };

        let mut messages = vec![
            lookup_crate(tmp.path(), raw, "serde").unwrap_err(),
            lookup_version(tmp.path(), raw, "serde", "1.0.228").unwrap_err(),
            prefetch_index(tmp.path(), std::slice::from_ref(&job)).unwrap_err(),
            format!("{job:?}"),
            // libraries' errors that quote the URL they were given
            index_for_url(tmp.path(), RegistryUrl("sparse+bob:s3cret@mirror.example/"))
                .err()
                .unwrap(),
            index_for_url(
                tmp.path(),
                RegistryUrl("sparse+HTTPS://bob:s3cret@mirror.example/"),
            )
            .err()
            .unwrap(),
            text(classify_ureq_error(
                ureq::Error::BadUri(format!("{} is missing host", &raw["sparse+".len()..])),
                "serde",
                url,
            )),
        ];
        for status in [302, 304, 401, 404, 429, 500] {
            let headers = http::HeaderMap::new();
            messages.push(text(classify_status(status, &headers, "serde", url)));
        }

        for msg in messages {
            assert!(msg.contains("***@"), "{msg}");
            assert!(!msg.contains("bob") && !msg.contains("s3cret"), "{msg}");
        }
    }

    /// tame-index names the cache directory `s3cret-<hash>` for this URL, and
    /// an error on writing the cache names the path.
    #[test]
    fn cache_write_errors_hide_a_token_in_the_user_part() {
        let tmp = tempfile::tempdir().unwrap();
        let url = RegistryUrl("sparse+https://s3cret:x-oauth-basic@mirror.example/");
        let idx = index_for_url(tmp.path(), url).unwrap();
        let cache = idx
            .cache()
            .cache_path(KrateName::crates_io("leaf").unwrap());
        assert!(cache.as_str().contains("/s3cret-"), "{cache}");

        // a file where `.cache` should be a directory
        let dot_cache = cache.ancestors().nth(3).unwrap();
        std::fs::write(dot_cache, "").unwrap();
        let err = write_cache_atomic(
            tmp.path(),
            &idx,
            KrateName::crates_io("leaf").unwrap(),
            b"",
            "Unknown",
        )
        .unwrap_err();
        assert!(err.to_string().contains("/s3cret-"), "{err}");

        let shown = url.hide_login_in(err);
        assert!(shown.contains("/registry/index/***/.cache"), "{shown}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }

    #[test]
    fn test_host_from_url() {
        assert_eq!(
            host_from_url("sparse+https://index.crates.io/").as_deref(),
            Some("index.crates.io")
        );
        assert_eq!(
            host_from_url(
                "sparse+https://artifactory.example.com/artifactory/api/cargo/crates-mirror/index/"
            )
            .as_deref(),
            Some("artifactory.example.com")
        );
        assert_eq!(
            host_from_url("sparse+https://mirror.example:8081/index/").as_deref(),
            Some("mirror.example")
        );
        // userinfo is not the host: the key must be where the request goes
        assert_eq!(
            host_from_url("sparse+https://internal-host:x@elsewhere.example/index/").as_deref(),
            Some("elsewhere.example")
        );
        assert_eq!(
            host_from_url("https://user@mirror.example/").as_deref(),
            Some("mirror.example")
        );
        // IPv6 literals: port split must not eat the address
        assert_eq!(
            host_from_url("sparse+https://[2001:db8::1]:8081/").as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(
            host_from_url("https://[::1]/index/").as_deref(),
            Some("::1")
        );
        // not https → no netrc lookup at all: credentials never go in clear
        assert_eq!(
            host_from_url("sparse+http://mirror.example:8081/index/"),
            None
        );
        assert_eq!(host_from_url("http://[::1]/index/"), None);
        assert_eq!(host_from_url("file:///srv/index/"), None);
        assert_eq!(host_from_url("sparse+ftp://mirror.example/"), None);
    }

    #[test]
    fn test_netrc_credentials_for_host() {
        let netrc = netrc::Netrc::parse(std::io::Cursor::new(
            "machine mirror.example login ci password s3cret\n\
             machine nopass.example login anonymous\n\
             default login fallback password catchall\n",
        ))
        .unwrap();
        assert_eq!(
            netrc_credentials_for_host(&netrc, "mirror.example"),
            Some(("ci".to_owned(), "s3cret".to_owned()))
        );
        // a machine entry without a password yields nothing (Basic auth needs both)
        assert_eq!(netrc_credentials_for_host(&netrc, "nopass.example"), None);
        // an unlisted host gets nothing — in particular not the `default` entry
        assert_eq!(
            netrc_credentials_for_host(&netrc, "elsewhere.example"),
            None
        );
        assert_eq!(
            netrc_credentials_for_host(&netrc, "mirror.example.evil.example"),
            None
        );
    }

    /// Integration test: fetch a crate from the remote sparse index into
    /// an empty cargo home (no pre-populated cache). Verifies that
    /// lookup_crate falls back to HTTP when the local cache misses.
    ///
    /// Requires network access — run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "requires network access"]
    fn fetch_from_remote_sparse_index_cold_cache() {
        use std::fs;
        let tmp = std::env::temp_dir().join("cargo-nix-plugin-test-cold-cache");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("create tempdir");

        // Empty cargo home — no local index cache at all.
        let result = lookup_crate(&tmp, "sparse+https://index.crates.io/", "serde");

        let _ = fs::remove_dir_all(&tmp);

        let krate = result.expect("should fetch serde from remote sparse index");
        assert!(!krate.versions.is_empty(), "serde should have versions");
        let v = find_version(&krate, "1.0.228");
        assert!(v.is_some(), "serde 1.0.228 should exist");
    }

    /// Regression: a cached index entry that predates the locked
    /// release (e.g. `cargo update` ran but the user's `~/.cargo` index
    /// cache is stale) must be treated as a miss and re-fetched, not
    /// taken as authoritative.
    ///
    /// We seed a synthetic cache containing only `serde 0.1.0`, then
    /// ask for `1.0.228` and verify both that `is_cached` says "no" and
    /// that `lookup_version` reaches past the stale file and finds it.
    ///
    /// Requires network access — run with `cargo test -- --ignored`.
    #[test]
    #[ignore = "requires network access"]
    fn lookup_version_refetches_stale_cache() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!(
            "cargo-nix-plugin-test-stale-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);

        // Seed via the real write path so the on-disk format is
        // whatever cargo/tame-index expects, not a hand-rolled byte layout.
        let url = CRATES_IO_SPARSE_URL;
        let idx = index_for_url(&tmp, RegistryUrl(url)).expect("create index");
        write_cache_atomic(
            &tmp,
            &idx,
            KrateName::crates_io("serde").unwrap(),
            br#"{"name":"serde","vers":"0.1.0","deps":[],"features":{},"cksum":"0000000000000000000000000000000000000000000000000000000000000000","yanked":false}"#,
            "etag: stale",
        )
        .expect("seed cache");

        // Stale entry satisfies the bare-name probe …
        assert!(is_cached(&tmp, url, "serde", "0.1.0"));
        // … but not the version we actually need.
        assert!(!is_cached(&tmp, url, "serde", "1.0.228"));

        let v = lookup_version(&tmp, url, "serde", "1.0.228").expect("re-fetch past stale cache");
        assert_eq!(v.version.as_str(), "1.0.228");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn index_url_with_a_query_or_fragment_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        for url in [
            "sparse+http://0.0.0.0:1/api/token#/",
            "sparse+http://0.0.0.0:1/api?key=s3cret/",
            "sparse+http://0.0.0.0:1/api?user=a@b&key=s3cret/",
        ] {
            let err = lookup_crate(tmp.path(), url, "serde").unwrap_err();
            assert!(err.contains("has a query or fragment"), "{err}");
            assert!(!err.contains("s3cret"), "{err}");
        }
    }

    #[test]
    fn response_that_does_not_parse_is_not_quoted() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("sparse+http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0u8; 4096]);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n\"s3cret\"",
                );
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let err = lookup_crate(tmp.path(), &url, "serde").unwrap_err();
        assert!(err.contains("failed to parse response"), "{err}");
        assert!(!err.contains("s3cret"), "{err}");
    }

    #[test]
    fn parse_retry_after_seconds() {
        let mut h = http::HeaderMap::new();
        h.insert(http::header::RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(120)));

        // Whitespace is trimmed.
        let mut h = http::HeaderMap::new();
        h.insert(http::header::RETRY_AFTER, "  5  ".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(5)));
    }

    #[test]
    fn parse_retry_after_missing_or_garbage() {
        // Missing.
        assert_eq!(parse_retry_after(&http::HeaderMap::new()), None);

        // Truly malformed value.
        let mut h = http::HeaderMap::new();
        h.insert(http::header::RETRY_AFTER, "not a date".parse().unwrap());
        assert_eq!(parse_retry_after(&h), None);
    }

    #[test]
    fn parse_retry_after_http_date() {
        // A date well in the future — exact delta varies, just bound it.
        let mut h = http::HeaderMap::new();
        h.insert(
            http::header::RETRY_AFTER,
            // RFC 1123 / IMF-fixdate.
            "Sun, 06 Nov 2050 08:49:37 GMT".parse().unwrap(),
        );
        let d = parse_retry_after(&h).expect("future date should parse");
        assert!(d > Duration::from_secs(60 * 60 * 24)); // > 1 day

        // A date in the past returns None (clock skew, stale header).
        let mut h = http::HeaderMap::new();
        h.insert(
            http::header::RETRY_AFTER,
            "Wed, 01 Jan 1990 00:00:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&h), None);
    }

    #[test]
    fn jitter_is_bounded() {
        for max in [1u64, 2, 100, 30_000] {
            for _ in 0..100 {
                let j = jitter_ms(max);
                assert!(j < max.max(1), "jitter {j} >= max {max}");
            }
        }
        // Edge cases.
        assert_eq!(jitter_ms(0), 0);
        assert_eq!(jitter_ms(1), 0);
    }

    #[test]
    fn retry_succeeds_immediately() {
        let mut calls = 0;
        let result: Result<i32, String> = retry_with_backoff("test", || {
            calls += 1;
            Ok(42)
        });
        assert_eq!(result, Ok(42));
        assert_eq!(calls, 1);
    }

    #[test]
    fn retry_aborts_on_permanent() {
        let mut calls = 0;
        let result: Result<i32, String> = retry_with_backoff("test", || {
            calls += 1;
            Err(FetchError::Permanent("nope".into()))
        });
        assert_eq!(result, Err("nope".into()));
        assert_eq!(calls, 1);
    }

    #[test]
    fn retry_succeeds_after_transient_failures() {
        let mut calls = 0;
        let result: Result<i32, String> = retry_with_backoff("test", || {
            calls += 1;
            if calls < 3 {
                Err(FetchError::Retryable {
                    msg: format!("attempt {calls} failed"),
                    // Force min jitter so the test stays fast.
                    delay: Some(Duration::from_millis(1)),
                })
            } else {
                Ok(42)
            }
        });
        assert_eq!(result, Ok(42));
        assert_eq!(calls, 3);
    }

    #[test]
    fn retry_gives_up_after_max_attempts() {
        let mut calls = 0;
        let result: Result<i32, String> = retry_with_backoff("test", || {
            calls += 1;
            Err(FetchError::Retryable {
                msg: "always fails".into(),
                delay: Some(Duration::from_millis(1)),
            })
        });
        assert_eq!(calls, MAX_ATTEMPTS as usize);
        let err = result.unwrap_err();
        assert!(err.contains("always fails"));
        assert!(err.contains("gave up"));
    }

    /// 304 means the conditional fetch hit a cache lookup_version already
    /// rejected — retrying can never resolve it.
    #[test]
    fn classify_status_304_is_permanent() {
        let h = http::HeaderMap::new();
        assert!(matches!(
            classify_status(304, &h, "serde", RegistryUrl("https://example/")),
            FetchError::Permanent(_)
        ));
    }
}
