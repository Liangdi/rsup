//! Which crates installed with `cargo install` have a newer version, by asking their registries.

use std::{cmp::Ordering, collections::HashSet, path::Path, sync::Arc, time::Duration};

use reqwest::{
    Client, Proxy, Response,
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
};
use semver::Version;
use serde_json::Value;
use tokio::{sync::Semaphore, task::JoinSet};
use url::Url;

use super::{InstalledCrate, config_toml, crates_meta::CrateSource, process::Invocation, registry};
use crate::tr;

/// The sparse index of crates.io itself, asked about crates.io crates unless the configuration
/// puts another one in its place.
const CRATES_IO_INDEX: &str = "https://index.crates.io/";

/// How long one request to a registry may take.
const TIMEOUT: Duration = Duration::from_secs(20);

/// How many registries are asked at once, so that a long list of crates is not a burst.
const AT_ONCE: usize = 8;

/// A crate with a newer version in the registry it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateUpdate {
    pub name: String,
    /// The version that was installed when the registry was asked.
    pub installed: String,
    /// The version an update installs.
    pub latest: String,
    /// Where the crate came from: two installs of one name can sit at the same version from
    /// different sources, and only the one that was asked is offered the update.
    pub source: CrateSource,
}

impl CrateUpdate {
    /// Whether this is what the registry said of `krate`, by what was asked of it: the name, the
    /// installed version, and the source.
    pub fn is_about(&self, krate: &InstalledCrate) -> bool {
        self.name == krate.name && self.installed == krate.version && self.source == krate.source
    }
}

/// What is said before `latest` is installed over the crate called `name` at `version`.
pub fn update_heading(name: &str, version: &str, latest: &str) -> String {
    tr!(
        "state.crates.update.heading",
        name = name,
        version = version,
        latest = latest
    )
}

/// What is said once the crate called `name` has been brought to `latest`.
pub fn update_done(name: &str, latest: &str) -> String {
    tr!("state.crates.update.done", name = name, latest = latest)
}

/// What is said when the crate called `name` could not be updated, and why.
pub fn update_failed(name: &str, reason: &str) -> String {
    tr!("state.crates.update.failed", name = name, reason = reason)
}

/// What asking the registries found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrateUpdates {
    /// The crates with a newer version, in the order they are installed.
    pub updates: Vec<CrateUpdate>,
    /// How many crates were asked about.
    pub checked: usize,
    /// How many of those answered: they were asked and their releases could be read. A crate that
    /// could not be asked at all is not among them, and neither is one whose answer failed.
    pub answered: usize,
    /// How many crates were passed over because they did not come from a registry.
    pub skipped: usize,
    /// The crates that could not be asked about, each with the reason.
    pub failed: Vec<(String, String)>,
}

/// Where a crate comes from, as far as asking about it and updating it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The registry keeps the crate at `index`, an address of its sparse index.
    Registry { index: Url, from: RegistryFrom },
    /// Not from a registry, so there is nothing to ask.
    Elsewhere,
}

/// How `cargo install` is pointed back at the registry a crate came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryFrom {
    /// crates.io itself: the default, with no flag at all.
    CratesIo,
    /// A `[registries.<name>]` entry, which `--registry <name>` names.
    Named(String),
    /// An index only a `[source.<name>]` names, or none at all: `--registry` would not know the
    /// name, so the address itself is given to `--index`.
    Address(String),
}

/// One request to make: the file of a registry's sparse index that lists a crate's versions, and
/// the token cargo would send it when it is one that wants a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub index: Url,
    /// `None` when nothing is saved for the registry, so the request goes without.
    pub token: Option<String>,
}

/// Where to ask about `krate`, and with which token; `Ok(None)` when it did not come from a
/// registry, so there is nothing to ask.
///
/// A crate that came from crates.io is asked at the index standing in for it, so that the answer
/// comes from where an update would.
pub fn ask(
    krate: &InstalledCrate,
    config: Option<&toml::Table>,
    credentials: Option<&toml::Table>,
) -> Result<Option<Ask>, String> {
    match origin(krate, config)? {
        Origin::Registry { index, from } => {
            let token = match &from {
                RegistryFrom::CratesIo => token_for(None, credentials, config),
                RegistryFrom::Named(name) => token_for(Some(name), credentials, config),
                RegistryFrom::Address(source) => {
                    let address = source.strip_prefix("sparse+").unwrap_or(source);
                    config
                        .and_then(|config| config_toml::name_at(config, address))
                        .and_then(|name| registry::credential(Some(name), credentials, config))
                }
            };
            Ok(Some(Ask { index, token }))
        }
        Origin::Elsewhere => Ok(None),
    }
}

/// Where `krate` can be asked about, and why it cannot when it cannot.
///
/// A crate that came from crates.io is asked at the index standing in for it, so that the answer
/// comes from where an update would.
pub fn origin(krate: &InstalledCrate, config: Option<&toml::Table>) -> Result<Origin, String> {
    let CrateSource::Registry(source) = &krate.source else {
        return Ok(Origin::Elsewhere);
    };
    let (index, from) = if krate.source.is_crates_io() {
        let index = config
            .and_then(config_toml::crates_io_index)
            .unwrap_or_else(|| CRATES_IO_INDEX.to_string());
        (index, RegistryFrom::CratesIo)
    } else {
        // A registry the configuration defines under `[registries]` is updated in place under
        // its name. One only a `[source]` names is addressed by its index instead: `--registry`
        // takes only the names `[registries]` defines, while `--index` takes the address itself.
        match config.and_then(|config| config_toml::registry_at(config, source)) {
            Some((name, index)) => {
                let Some(address) = index.strip_prefix("sparse+") else {
                    return Err(tr!("core.crates.registry.not_sparse"));
                };
                (address.to_string(), RegistryFrom::Named(name.to_string()))
            }
            None => {
                // A `[source.<name>]` may name the same index, though not as a registry
                // `--registry` knows it: the address it writes goes to `--index` instead.
                let Some((_, index)) =
                    config.and_then(|config| config_toml::source_registry_at(config, source))
                else {
                    return Err(tr!("core.crates.registry.undefined"));
                };
                let Some(address) = index.strip_prefix("sparse+") else {
                    return Err(tr!("core.crates.registry.not_sparse"));
                };
                (
                    address.to_string(),
                    RegistryFrom::Address(index.to_string()),
                )
            }
        }
    };
    let Some(path) = index_path(&krate.name) else {
        return Err(tr!("core.crates.lookup", name = krate.name));
    };
    Ok(Origin::Registry {
        index: crate_url(&index, &path)?,
        from,
    })
}

/// Asks the registries which of `crates` have a newer version.
///
/// Talks to the registries' sparse indexes over HTTP, through the proxy cargo would use, and with
/// the token cargo would send: `credentials` is what `credentials.toml` holds. A crate that did
/// not come from a registry is passed over, and one that cannot be asked about is reported. Fails
/// only when no request can be made at all.
pub fn check(
    crates: &[InstalledCrate],
    config: Option<&toml::Table>,
    credentials: Option<&toml::Table>,
) -> Result<CrateUpdates, String> {
    let mut found = CrateUpdates::default();
    let mut asked = Vec::new();
    for krate in crates {
        match ask(krate, config, credentials) {
            Ok(Some(ask)) => asked.push((krate, ask)),
            Ok(None) => found.skipped += 1,
            Err(reason) => found.failed.push((krate.name.clone(), reason)),
        }
    }
    found.checked = asked.len();
    let answers = ask_indexes(
        &asked.iter().map(|(_, ask)| ask.clone()).collect::<Vec<_>>(),
        config,
    )?;
    for ((krate, _), answer) in asked.iter().zip(answers) {
        found.record(krate, answer);
    }
    Ok(found)
}

impl CrateUpdates {
    /// Counts what one registry said about `krate`: an answer read is counted as answered, a
    /// failure is reported with the others.
    fn record(&mut self, krate: &InstalledCrate, answer: Result<Vec<Release>, String>) {
        let answer = answer.and_then(|releases| {
            let installed = krate
                .version
                .parse()
                .map_err(|_| tr!("core.crates.version.invalid", version = krate.version))?;
            Ok(latest(&releases, &installed).map(ToString::to_string))
        });
        match answer {
            Ok(Some(latest)) => {
                self.answered += 1;
                self.updates.push(CrateUpdate {
                    name: krate.name.clone(),
                    installed: krate.version.clone(),
                    latest,
                    source: krate.source.clone(),
                });
            }
            Ok(None) => self.answered += 1,
            Err(reason) => self.failed.push((krate.name.clone(), reason)),
        }
    }
}

/// The crates that are still installed at the version the registry was asked about, with what the
/// registry said of them, in the order of `updates`: an update is only good while the crate has
/// not moved since.
pub fn outdated<'a>(
    crates: &'a [InstalledCrate],
    updates: &'a [CrateUpdate],
) -> impl Iterator<Item = (&'a InstalledCrate, &'a CrateUpdate)> {
    updates.iter().filter_map(move |update| {
        let krate = crates.iter().find(|krate| update.is_about(krate))?;
        Some((krate, update))
    })
}

/// Asks every index for all it lists, at most [`AT_ONCE`] at a time, and answers in the order
/// asked.
///
/// Talks to the registries' sparse indexes over HTTP, through the proxy cargo would use, with the
/// token of each that wants one. Fails only when no request can be made at all; an index that
/// cannot be asked is reported in its place.
pub fn ask_indexes(
    asks: &[Ask],
    config: Option<&toml::Table>,
) -> Result<Vec<Result<Vec<Release>, String>>, String> {
    if asks.is_empty() {
        return Ok(Vec::new());
    }
    let mut builder = Client::builder()
        .timeout(TIMEOUT)
        .user_agent(concat!("rsup/", env!("CARGO_PKG_VERSION")));
    if let Some(proxy) = proxy(config) {
        let parsed = Proxy::all(&proxy)
            .map_err(|error| tr!("core.proxy.invalid", proxy = proxy, error = error))?;
        builder = builder.proxy(parsed);
    }
    let client = builder
        .build()
        .map_err(|error| tr!("core.request.failed", error = error))?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| tr!("core.request.failed", error = error))?;
    Ok(runtime.block_on(releases(&client, asks)))
}

/// The command that brings `krate` up to `version`.
///
/// It runs like [`super::crates_meta::uninstall`] does: the toolchain's own `cargo`, in the Cargo
/// home. It installs from the registry the crate came from, and asks for what the original
/// install asked for, so that the new version takes the old one's place.
pub fn update(
    cargo: &Path,
    cargo_home: &Path,
    krate: &InstalledCrate,
    version: &str,
    config: Option<&toml::Table>,
    host: Option<&str>,
) -> Result<Invocation, String> {
    let Origin::Registry { from, .. } = origin(krate, config)? else {
        return Err(tr!("core.crates.not_from_registry", name = krate.name));
    };
    let options = &krate.options;
    let mut args = vec![
        "install".to_string(),
        krate.name.clone(),
        "--version".to_string(),
        version.to_string(),
    ];
    match &from {
        RegistryFrom::CratesIo => {}
        RegistryFrom::Named(name) => args.extend(["--registry".to_string(), name.clone()]),
        RegistryFrom::Address(source) => args.extend(["--index".to_string(), source.clone()]),
    }
    if options.all_features {
        args.push("--all-features".to_string());
    }
    if options.no_default_features {
        args.push("--no-default-features".to_string());
    }
    if !options.features.is_empty() {
        args.extend(["--features".to_string(), options.features.join(" ")]);
    }
    // `release` and the host are what an install falls back to.
    if let Some(profile) = options
        .profile
        .as_deref()
        .filter(|profile| *profile != "release")
    {
        args.extend(["--profile".to_string(), profile.to_string()]);
    }
    if let Some(target) = options
        .target
        .as_deref()
        .filter(|target| *target != host.unwrap_or(""))
    {
        args.extend(["--target".to_string(), target.to_string()]);
    }
    // `cargo install` builds, and the bar it draws while it builds is where it counts what is
    // left to do.
    Ok(Invocation {
        program: cargo.to_path_buf(),
        args,
        directory: Some(cargo_home.to_path_buf()),
        env: Vec::new(),
        timeout: None,
    }
    .reporting_progress())
}

/// The file in the index that stands in for crates.io which lists the versions of `name`.
pub fn crates_io_index_file(name: &str, config: Option<&toml::Table>) -> Result<Url, String> {
    let index = config
        .and_then(config_toml::crates_io_index)
        .unwrap_or_else(|| CRATES_IO_INDEX.to_string());
    index_file(name, &index)
}

/// The file in the sparse registry whose address is `index` which lists the versions of `name`.
pub fn registry_index_file(name: &str, index: &str) -> Result<Url, String> {
    index_file(name, index)
}

/// The token cargo would send to the registry at `index`, the address of its sparse index: the one
/// saved for the name the configuration keeps that index under. `None` when nothing says which
/// name that is, or nothing is saved for it — a registry the configuration does not define cannot
/// have been logged in to.
pub fn registry_token(
    index: &str,
    config: Option<&toml::Table>,
    credentials: Option<&toml::Table>,
) -> Option<String> {
    let name = config.and_then(|config| config_toml::name_at(config, index))?;
    registry::credential(Some(name), credentials, config)
}

/// The token cargo would send to the index standing in for crates.io: the one of the source that
/// replaces it, else crates.io's own.
pub fn crates_io_token(
    config: Option<&toml::Table>,
    credentials: Option<&toml::Table>,
) -> Option<String> {
    config
        .and_then(config_toml::crates_io_source)
        .and_then(|name| registry::credential(Some(&name), credentials, config))
        .or_else(|| registry::credential(None, credentials, config))
}

/// The token cargo would send to `registry` (`None` is crates.io, which another source may stand
/// in for and keep the token).
fn token_for(
    registry: Option<&str>,
    credentials: Option<&toml::Table>,
    config: Option<&toml::Table>,
) -> Option<String> {
    registry.map_or_else(
        || crates_io_token(config, credentials),
        |name| registry::credential(Some(name), credentials, config),
    )
}

fn index_file(name: &str, index: &str) -> Result<Url, String> {
    let Some(path) = index_path(name) else {
        return Err(tr!("core.crates.lookup", name = name));
    };
    crate_url(index, &path)
}

/// The proxy to go through, as cargo picks one: `CARGO_HTTP_PROXY`, otherwise `[http] proxy` in
/// the configuration. `None` leaves it to reqwest, which reads the environment's own proxy
/// variables, and failing those the system's proxy settings.
fn proxy(config: Option<&toml::Table>) -> Option<String> {
    if let Some(proxy) = std::env::var_os("CARGO_HTTP_PROXY") {
        return Some(proxy.to_string_lossy().into_owned());
    }
    config?
        .get("http")
        .and_then(toml::Value::as_table)
        .and_then(|http| http.get("proxy"))
        .and_then(toml::Value::as_str)
        .map(str::to_string)
}

/// Where the index keeps crate `name`: its path under the index's address; `None` for a name that
/// is not plain ASCII, which no registry has.
///
/// The registry lays its crates out to keep any one directory small.
pub fn index_path(name: &str) -> Option<String> {
    if name.is_empty() || !name.is_ascii() {
        return None;
    }
    let name = name.to_ascii_lowercase();
    Some(match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{}", &name[..1], name),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    })
}

/// An index is a directory, so the crate's file sits under it wherever the address ends.
fn crate_url(index: &str, path: &str) -> Result<Url, String> {
    let index = format!("{}/", index.trim_end_matches('/'));
    Url::parse(&format!("{index}{path}"))
        .map_err(|_| tr!("core.registry.invalid_url", index = index))
}

/// One version of a crate as its index lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub yanked: bool,
    /// The oldest rustc the release says it builds with, when it says.
    pub rust_version: Option<Version>,
}

/// Reads an index file: one JSON object per version, in no particular order.
pub fn parse_index(index: &str) -> Vec<Release> {
    index
        .lines()
        .filter_map(|line| {
            let entry: Value = serde_json::from_str(line).ok()?;
            Some(Release {
                version: Version::parse(entry.get("vers")?.as_str()?).ok()?,
                yanked: entry
                    .get("yanked")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                rust_version: entry
                    .get("rust_version")
                    .and_then(Value::as_str)
                    .and_then(rust_version),
            })
        })
        .collect()
}

/// The rustc a release or a package says it needs, `1.56` as an index or a manifest writes it
/// being `1.56.0`.
pub fn rust_version(needs: &str) -> Option<Version> {
    let mut parts: Vec<&str> = needs.trim().split('.').collect();
    match parts.as_slice() {
        [_] | [_, _] => {
            parts.resize(3, "0");
            Version::parse(&parts.join(".")).ok()
        }
        _ => Version::parse(needs.trim()).ok(),
    }
}

/// The version to update an installation of `installed` to: the newest release that is newer
/// than it and not yanked; `None` when it is already the newest.
///
/// A pre-release is passed over unless the installed version is itself a pre-release: then only a
/// pre-release of the same major.minor.patch counts, so that following a beta stays a choice.
pub fn latest<'a>(releases: &'a [Release], installed: &Version) -> Option<&'a Version> {
    releases
        .iter()
        .filter(|release| !release.yanked && replaces(&release.version, installed))
        .map(|release| &release.version)
        .max()
}

/// Whether `version` should take the place of `installed`.
///
/// Versions that differ only in build metadata have the same precedence, so neither replaces the
/// other.
fn replaces(version: &Version, installed: &Version) -> bool {
    version.cmp_precedence(installed) == Ordering::Greater
        && (version.pre.is_empty()
            || (!installed.pre.is_empty()
                && (version.major, version.minor, version.patch)
                    == (installed.major, installed.minor, installed.patch)))
}

/// The hosts that answered, once asked without a token, that they want one. Cargo asks once and
/// remembers, so that a registry that wants a token is not asked twice for every crate; so does
/// this, by host, and only for the run.
type Needing = Arc<tokio::sync::Mutex<HashSet<String>>>;

/// Asks every index, at most [`AT_ONCE`] at a time, and answers in the order asked.
async fn releases(client: &Client, asks: &[Ask]) -> Vec<Result<Vec<Release>, String>> {
    let at_once = Arc::new(Semaphore::new(AT_ONCE));
    let needing = Needing::default();
    let mut tasks = JoinSet::new();
    for (position, ask) in asks.iter().enumerate() {
        // Waiting for a permit is what holds the queue back; the permit leaves with the request.
        let permit = at_once.clone().acquire_owned().await;
        let (client, ask, wanting) = (client.clone(), ask.clone(), needing.clone());
        tasks.spawn(async move {
            let _permit = permit;
            (position, listed(&client, &ask, &wanting).await)
        });
    }

    let mut answers: Vec<Option<Result<Vec<Release>, String>>> =
        (0..asks.len()).map(|_| None).collect();
    while let Some(answer) = tasks.join_next().await {
        if let Ok((position, answer)) = answer {
            answers[position] = Some(answer);
        }
    }
    answers
        .into_iter()
        .map(|answer| answer.unwrap_or_else(|| Err(tr!("core.registry.no_answer"))))
        .collect()
}

/// Every version the crate's file at `ask.index` lists.
///
/// The first request of a registry goes without the token, as cargo's does, so that a registry
/// that wants none — a mirror of crates.io — is never handed one; the one that answers `401` is
/// asked again with it, and remembered for the rest of the run.
async fn listed(client: &Client, ask: &Ask, needing: &Needing) -> Result<Vec<Release>, String> {
    let host = ask.index.host_str().unwrap_or_default().to_string();
    let token = ask.token.as_deref();
    // A registry that wanted a token earlier in the run is sent it straight away; otherwise the
    // first request goes without, and the answer says whether one is wanted.
    let mut sent = token.is_some() && needing.lock().await.contains(&host);
    let mut response = request(client, &ask.index, if sent { token } else { None }).await?;
    if matches!(response.status().as_u16(), 401 | 403)
        && !sent
        && let Some(token) = token
    {
        needing.lock().await.insert(host);
        sent = true;
        response = request(client, &ask.index, Some(token)).await?;
    }
    let status = response.status();
    let index = response.text().await.map_err(describe)?;
    if !status.is_success() {
        return Err(match (status.as_u16(), sent) {
            (404, _) => tr!("core.registry.no_package"),
            // Without a token of its own there is nothing more to try; with one, the registry
            // turned it down.
            (401 | 403, false) => tr!("core.registry.needs_login"),
            (401 | 403, true) => tr!("core.registry.rejected_token"),
            _ => tr!("core.registry.status", status = status),
        });
    }
    Ok(parse_index(&index))
}

/// One request to `index`, with `token` in `Authorization` when there is one.
///
/// Cargo sends the token as it is, with no scheme in front of it; and it asks for the
/// one-object-per-line form of the index, which a registry may answer in a denser one to a client
/// that does not.
async fn request(client: &Client, index: &Url, token: Option<&str>) -> Result<Response, String> {
    let mut request = client
        .get(index.clone())
        .header(ACCEPT, HeaderValue::from_static("text/json"));
    if let Some(token) = token {
        let token = HeaderValue::from_str(token).map_err(|_| tr!("core.registry.token.header"))?;
        request = request.header(AUTHORIZATION, token);
    }
    request.send().await.map_err(describe)
}

/// Why a request to a registry came to nothing, leaving out the address it went to: the crate
/// is named beside the reason.
fn describe(error: reqwest::Error) -> String {
    if error.is_timeout() {
        tr!("core.request.timeout")
    } else {
        tr!("core.request.failed", error = error.without_url())
    }
}

#[cfg(test)]
mod tests {
    use super::super::crates_meta::InstallOptions;
    use super::*;

    fn versions(list: &str) -> Vec<Release> {
        list.split_whitespace()
            .map(|version| Release {
                version: Version::parse(version.trim_end_matches('*')).unwrap(),
                yanked: version.ends_with('*'),
                rust_version: None,
            })
            .collect()
    }

    fn release(version: &str, yanked: bool) -> Release {
        Release {
            version: Version::parse(version).unwrap(),
            yanked,
            rust_version: None,
        }
    }

    fn crate_(name: &str, version: &str, source: &str) -> InstalledCrate {
        let mut crates = super::super::crates_meta::parse(&format!(
            r#"{{"installs": {{"{name} {version} ({source})": {{"bins": ["{name}"]}}}}}}"#
        ))
        .unwrap();
        crates.remove(0)
    }

    fn version(version: &str) -> Version {
        Version::parse(version).unwrap()
    }

    #[test]
    fn a_crate_is_counted_as_answered_only_once_its_releases_were_read() {
        let mut found = CrateUpdates::default();
        let krate = crate_("tool", "1.0.0", "registry+https://index.crates.io/");
        // One that has a newer version, one that is current, and one whose index did not answer.
        found.record(&krate, Ok(versions("1.0.0 1.1.0")));
        found.record(&krate, Ok(versions("1.0.0")));
        found.record(&krate, Err("registry 里没有这个包".into()));

        assert_eq!(
            found.answered, 2,
            "only the two that were read count as answered"
        );
        assert_eq!(found.updates.len(), 1);
        assert_eq!(found.failed.len(), 1);
    }

    #[test]
    fn a_crate_is_found_at_the_path_its_registry_files_it_under() {
        let cases = [
            ("a", "1/a"),
            ("ab", "2/ab"),
            ("abc", "3/a/abc"),
            ("abcd", "ab/cd/abcd"),
            ("clap", "cl/ap/clap"),
            ("ripgrep", "ri/pg/ripgrep"),
            ("cargo-expand", "ca/rg/cargo-expand"),
            ("RipGrep", "ri/pg/ripgrep"),
        ];
        for (name, path) in cases {
            assert_eq!(index_path(name).as_deref(), Some(path), "{name}");
        }
        assert_eq!(index_path(""), None);
        assert_eq!(index_path("工具"), None);
    }

    #[test]
    fn an_index_file_yields_its_releases_and_skips_what_it_cannot_read() {
        let index = "\
{\"name\":\"tool\",\"vers\":\"1.1.0\",\"deps\":[],\"cksum\":\"…\",\"features\":{},\"yanked\":false,\"rust_version\":\"1.56\",\"links\":null,\"v\":1,\"features2\":{}}\n\
{\"name\":\"tool\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"…\",\"features\":{},\"yanked\":true,\"rust_version\":\"soon\",\"links\":null,\"v\":1}\n\
{\"name\":\"tool\",\"vers\":\"2.0.0-beta.1\",\"deps\":[],\"cksum\":\"…\",\"features\":{},\"yanked\":false,\"links\":null}\n\
{\"name\":\"tool\",\"vers\":\"not a version\",\"yanked\":false}\n\
not json\n\
\n";

        assert_eq!(
            parse_index(index),
            vec![
                Release {
                    rust_version: Some(version("1.56.0")),
                    ..release("1.1.0", false)
                },
                release("1.0.0", true),
                release("2.0.0-beta.1", false),
            ]
        );
        assert_eq!(parse_index(""), Vec::<Release>::new());
        // The dense form a registry may answer in is not one object per line.
        assert_eq!(
            parse_index(r#"{"v":2,"vers":[["1.0.0"]]}"#),
            Vec::<Release>::new()
        );
    }

    #[test]
    fn the_rustc_a_release_needs_is_two_numbers_long_where_a_version_has_three() {
        assert_eq!(rust_version("1.56"), Some(version("1.56.0")));
        assert_eq!(rust_version("1"), Some(version("1.0.0")));
        assert_eq!(rust_version(" 1.85.1 "), Some(version("1.85.1")));
        assert_eq!(rust_version("soon"), None);
        assert_eq!(rust_version(""), None);
    }

    #[test]
    fn the_update_goes_to_the_newest_release_that_is_newer_and_not_yanked() {
        let cases: [(&str, &str, Option<&str>); 10] = [
            // The index is not sorted, as registries append versions as they are published.
            ("1.0.0", "1.1.0 1.0.1 1.0.0", Some("1.1.0")),
            ("1.0.0", "1.0.0 1.0.1 1.1.0*", Some("1.0.1")),
            ("1.0.0", "1.0.0", None),
            ("1.0.0", "", None),
            // A pre-release is not pushed onto a stable installation.
            ("1.0.0", "1.0.0 1.1.0-beta.1", None),
            // … but a newer pre-release of the one installed is.
            (
                "1.1.0-beta.1",
                "1.0.0 1.1.0-beta.1 1.1.0-beta.2",
                Some("1.1.0-beta.2"),
            ),
            // A pre-release of another version is not.
            ("1.1.0-beta.1", "1.1.0-beta.1 1.2.0-alpha.1", None),
            // The release that supersedes the pre-release installed is.
            ("1.1.0-beta.1", "1.1.0-beta.1 1.1.0", Some("1.1.0")),
            // Build metadata does not make a version newer.
            ("1.0.0+build.1", "1.0.0+build.2", None),
            // A backported release of an older series is older.
            ("2.20.5", "2.20.5 1.5.6", None),
        ];
        for (installed, index, expected) in cases {
            assert_eq!(
                latest(&versions(index), &version(installed)).map(ToString::to_string),
                expected.map(str::to_string),
                "installed {installed}, index {index}"
            );
        }
    }

    fn config(text: &str) -> toml::Table {
        text.parse().unwrap()
    }

    const MIRRORED: &str = "[source.crates-io]\nreplace-with = 'aliyun'\n[source.aliyun]\nregistry = \"sparse+https://mirrors.aliyun.com/crates.io-index\"\n\
[registries.rsproxy-sparse]\nindex = \"sparse+https://rsproxy.cn/index/\"\n";

    #[test]
    fn a_crate_from_crates_io_is_asked_at_whichever_index_stands_in_for_it() {
        let git_form = crate_(
            "cargo-edit",
            "0.13.14",
            "registry+https://github.com/rust-lang/crates.io-index",
        );
        let sparse_form = crate_("just", "1.59.0", "sparse+https://index.crates.io/");

        let mirrored = Origin::Registry {
            index: Url::parse("https://mirrors.aliyun.com/crates.io-index/ca/rg/cargo-edit")
                .unwrap(),
            from: RegistryFrom::CratesIo,
        };
        // The index is joined onto as a directory, whether or not its address ends in a slash.
        assert_eq!(origin(&git_form, Some(&config(MIRRORED))), Ok(mirrored));
        assert_eq!(
            origin(&sparse_form, Some(&config(MIRRORED))).unwrap(),
            Origin::Registry {
                index: Url::parse("https://mirrors.aliyun.com/crates.io-index/ju/st/just").unwrap(),
                from: RegistryFrom::CratesIo,
            }
        );

        let own = Origin::Registry {
            index: Url::parse("https://index.crates.io/ca/rg/cargo-edit").unwrap(),
            from: RegistryFrom::CratesIo,
        };
        assert_eq!(origin(&git_form, None), Ok(own.clone()));
        let unused =
            "[source.aliyun]\nregistry = \"sparse+https://mirrors.aliyun.com/crates.io-index/\"\n";
        assert_eq!(origin(&git_form, Some(&config(unused))), Ok(own.clone()));
        let git_index = "[source.crates-io]\nreplace-with = 'tuna'\n[source.tuna]\ngit = \"https://mirrors.tuna.tsinghua.edu.cn/git/crates.io-index.git\"\n";
        assert_eq!(origin(&git_form, Some(&config(git_index))), Ok(own));
    }

    #[test]
    fn a_crate_from_another_registry_is_asked_there_once_the_configuration_names_it() {
        let krate = crate_("starship", "1.24.2", "sparse+https://rsproxy.cn/index/");

        assert_eq!(
            origin(&krate, Some(&config(MIRRORED))),
            Ok(Origin::Registry {
                index: Url::parse("https://rsproxy.cn/index/st/ar/starship").unwrap(),
                from: RegistryFrom::Named("rsproxy-sparse".into()),
            })
        );
        // Named only as a source: `--registry` would not know the name, so the address the
        // source writes goes to `--index` instead. Without a source either, nothing says where
        // the index is.
        let source_only =
            "[source.rsproxy-sparse]\nregistry = \"sparse+https://rsproxy.cn/index/\"\n";
        assert_eq!(
            origin(&krate, Some(&config(source_only))),
            Ok(Origin::Registry {
                index: Url::parse("https://rsproxy.cn/index/st/ar/starship").unwrap(),
                from: RegistryFrom::Address("sparse+https://rsproxy.cn/index/".into()),
            })
        );
        assert_eq!(
            origin(&krate, None).unwrap_err(),
            "Cargo 配置里没有定义它所在的 registry，无法从原处更新"
        );

        // A registry with a git index is named in the configuration, and still cannot be asked.
        let git = crate_("tool", "1.0.0", "registry+https://git.example.com/index");
        let company = "[registries.company]\nindex = \"https://git.example.com/index\"\n";
        assert_eq!(
            origin(&git, Some(&config(company))).unwrap_err(),
            "它所在的 registry 用的不是稀疏索引（sparse），无法查询"
        );
        assert_eq!(
            origin(&git, None).unwrap_err(),
            "Cargo 配置里没有定义它所在的 registry，无法从原处更新"
        );
    }

    #[test]
    fn a_crate_that_did_not_come_from_a_registry_has_nothing_to_be_asked() {
        let config = config(MIRRORED);
        for source in [
            "git+https://github.com/BurntSushi/ripgrep?branch=master#86f95c9daa",
            "path+file:///Users/demo/work/site",
            "some+thing",
        ] {
            assert_eq!(
                ask(&crate_("tool", "1.0.0", source), Some(&config), None),
                Ok(None),
                "{source}"
            );
        }
    }

    /// A configuration naming a registry of its own, which wants a token.
    const PRIVATE: &str =
        "[registries.example]\nindex = \"sparse+https://git.example.com/cargo/\"\n";

    #[test]
    fn a_crate_is_asked_with_the_token_saved_for_the_registry_it_comes_from() {
        let krate = crate_("tool", "1.2.0", "sparse+https://git.example.com/cargo/");
        let file = "[registries.example]\ntoken = \"secret\"\n";
        let asked = |config: Option<&toml::Table>, credentials: Option<&toml::Table>| {
            ask(&krate, config, credentials).unwrap().unwrap()
        };

        let private = config(PRIVATE);
        let saved = config(file);
        assert_eq!(
            asked(Some(&private), Some(&saved)),
            Ask {
                index: Url::parse("https://git.example.com/cargo/to/ol/tool").unwrap(),
                token: Some("secret".into()),
            }
        );
        // Nothing saved for it: the request goes without, and the registry is asked anonymously.
        assert_eq!(
            asked(Some(&private), None),
            Ask {
                index: Url::parse("https://git.example.com/cargo/to/ol/tool").unwrap(),
                token: None,
            }
        );
        // A token saved where cargo kept them before it had a file of their own counts too.
        let legacy = config(&format!("{PRIVATE}token = \"old\"\n"));
        assert_eq!(asked(Some(&legacy), None).token.as_deref(), Some("old"));
    }

    #[test]
    fn a_crate_from_crates_io_is_asked_with_the_token_of_the_source_that_replaces_it() {
        let krate = crate_(
            "just",
            "1.59.0",
            "registry+https://github.com/rust-lang/crates.io-index",
        );
        let mirrored = config(MIRRORED);
        let asked = |credentials: &toml::Table| {
            ask(&krate, Some(&mirrored), Some(credentials))
                .unwrap()
                .unwrap()
                .token
        };

        assert_eq!(
            asked(&config("[registries.aliyun]\ntoken = \"mirror\"\n")),
            Some("mirror".into())
        );
        // Without one for the mirror, crates.io's own is what cargo would send.
        assert_eq!(
            asked(&config("[registry]\ntoken = \"crates\"\n")),
            Some("crates".into())
        );
    }

    #[test]
    fn a_registry_the_configuration_does_not_name_is_asked_without_a_token() {
        // Nothing says which name a token for that index would be saved under.
        assert_eq!(
            registry_token("https://git.example.com/cargo/", None, None),
            None
        );
        assert_eq!(
            registry_token(
                "https://git.example.com/cargo/",
                Some(&config(PRIVATE)),
                None
            ),
            None
        );
        assert_eq!(
            registry_token(
                "https://git.example.com/cargo/",
                Some(&config(PRIVATE)),
                Some(&config("[registries.example]\ntoken = \"secret\"\n"))
            ),
            Some("secret".into())
        );
        // The name is matched however either side writes the address: with `sparse+` in front, or
        // a slash at the end.
        assert_eq!(
            registry_token(
                "https://git.example.com/cargo",
                Some(&config(PRIVATE)),
                Some(&config("[registries.example]\ntoken = \"secret\"\n"))
            ),
            Some("secret".into())
        );
        // A registry the configuration only replaces a source with is named there too.
        let replaced =
            config("[source.example]\nregistry = \"sparse+https://git.example.com/cargo/\"\n");
        assert_eq!(
            registry_token(
                "https://git.example.com/cargo/",
                Some(&replaced),
                Some(&config("[registries.example]\ntoken = \"secret\"\n"))
            ),
            Some("secret".into())
        );
    }

    #[test]
    fn updating_installs_the_new_version_as_the_old_one_was_installed() {
        let cargo = Path::new("/toolchain/bin/cargo");
        let home = Path::new("/srv/cargo");
        let host = Some("aarch64-apple-darwin");
        let plain = crate_(
            "just",
            "1.59.0",
            "registry+https://github.com/rust-lang/crates.io-index",
        );
        let command = |krate: &InstalledCrate, version: &str| {
            update(cargo, home, krate, version, None, host).unwrap()
        };

        assert_eq!(
            command(&plain, "1.60.0"),
            Invocation::new(
                "/toolchain/bin/cargo",
                &["install", "just", "--version", "1.60.0"]
            )
            .in_directory("/srv/cargo")
            // How far the build has got is in the bar it draws, and it draws none unless told to
            // whatever its output is.
            .reporting_progress()
        );
    }

    #[test]
    fn updating_keeps_the_registry_the_features_the_profile_and_the_target_of_the_install() {
        let host = Some("aarch64-apple-darwin");
        let mut krate = crate_("starship", "1.24.2", "sparse+https://rsproxy.cn/index/");
        krate.options = InstallOptions {
            features: vec!["serde/derive".into(), "color".into()],
            all_features: false,
            no_default_features: true,
            profile: Some("dev".into()),
            target: Some("x86_64-unknown-linux-gnu".into()),
        };

        let updated = update(
            Path::new("/toolchain/bin/cargo"),
            Path::new("/srv/cargo"),
            &krate,
            "1.25.0",
            Some(&config(MIRRORED)),
            Some("aarch64-apple-darwin"),
        )
        .unwrap();

        assert_eq!(updated.directory.as_deref(), Some(Path::new("/srv/cargo")));
        assert_eq!(
            updated.args,
            [
                "install",
                "starship",
                "--version",
                "1.25.0",
                "--registry",
                "rsproxy-sparse",
                "--no-default-features",
                "--features",
                "serde/derive color",
                "--profile",
                "dev",
                "--target",
                "x86_64-unknown-linux-gnu",
            ]
        );

        // The defaults are left to cargo: the release profile, and the target when it is the host.
        krate.options = InstallOptions {
            profile: Some("release".into()),
            target: Some("aarch64-apple-darwin".into()),
            ..Default::default()
        };
        let args = update(
            Path::new("/cargo"),
            Path::new("/srv/cargo"),
            &krate,
            "1.25.0",
            Some(&config(MIRRORED)),
            host,
        )
        .unwrap()
        .args;
        assert_eq!(
            args,
            [
                "install",
                "starship",
                "--version",
                "1.25.0",
                "--registry",
                "rsproxy-sparse"
            ]
        );
        // A registry only a source names is addressed by its index instead.
        let source_only =
            config("[source.rsproxy-sparse]\nregistry = \"sparse+https://rsproxy.cn/index/\"\n");
        assert_eq!(
            update(
                Path::new("/cargo"),
                Path::new("/srv/cargo"),
                &krate,
                "1.25.0",
                Some(&source_only),
                host
            )
            .unwrap()
            .args,
            [
                "install",
                "starship",
                "--version",
                "1.25.0",
                "--index",
                "sparse+https://rsproxy.cn/index/",
            ]
        );
        // Without one, and for a registry with a git index, the update is refused rather than
        // installed from somewhere else.
        assert_eq!(
            update(
                Path::new("/cargo"),
                Path::new("/srv/cargo"),
                &krate,
                "1.25.0",
                None,
                host
            )
            .unwrap_err(),
            "Cargo 配置里没有定义它所在的 registry，无法从原处更新"
        );
        let git = crate_("tool", "1.0.0", "registry+https://git.example.com/index");
        assert_eq!(
            update(
                Path::new("/cargo"),
                Path::new("/srv/cargo"),
                &git,
                "1.0.1",
                None,
                host
            )
            .unwrap_err(),
            "Cargo 配置里没有定义它所在的 registry，无法从原处更新"
        );
    }

    #[test]
    fn a_crate_without_a_registry_is_not_updated() {
        let krate = crate_(
            "site-gen",
            "0.4.0",
            "git+https://github.com/example/site-gen",
        );

        assert_eq!(
            update(
                Path::new("/cargo"),
                Path::new("/srv/cargo"),
                &krate,
                "0.5.0",
                None,
                None
            )
            .unwrap_err(),
            "site-gen 不是从 registry 安装的，无法更新"
        );
    }

    /// Serves one answer to the first request that comes, and hangs up after.
    fn serving(response: String) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut asked = [0u8; 2048];
                _ = stream.read(&mut asked);
                _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://127.0.0.1:{port}/a"), thread)
    }

    /// Takes the first request that comes and never answers it.
    fn silent() -> (String, std::thread::JoinHandle<()>) {
        use std::io::Read as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut asked = [0u8; 2048];
                _ = stream.read(&mut asked);
                std::thread::sleep(Duration::from_millis(800));
            }
        });
        (format!("http://127.0.0.1:{port}/a"), thread)
    }

    /// One registry that does not answer in time, and another that cannot be reached at all,
    /// leave the answers of the rest as they are: a check is only as good as the ones it did get.
    #[test]
    fn a_registry_that_times_out_does_not_take_the_others_with_it() {
        let body = "{\"vers\":\"1.2.0\"}\n";
        let (answered, answered_thread) = serving(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        let (silent, silent_thread) = silent();
        let ask = |at: String| Ask {
            index: Url::parse(&at).unwrap(),
            token: None,
        };

        let client = Client::builder()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let answers = runtime.block_on(releases(
            &client,
            &[
                ask(answered),
                ask(silent),
                // Nothing listens on port 1.
                ask("http://127.0.0.1:1/a".into()),
            ],
        ));

        assert_eq!(answers[0].as_ref().unwrap(), &versions("1.2.0"));
        assert_eq!(answers[1].as_ref().unwrap_err(), "请求超时");
        assert!(answers[2].is_err());

        answered_thread.join().unwrap();
        silent_thread.join().unwrap();
    }

    #[test]
    fn an_update_is_offered_only_while_the_same_install_is_still_there() {
        let first = crate_("tool", "1.0.0", "registry+https://index.crates.io/");
        let elsewhere = crate_("tool", "1.0.0", "registry+https://example.com/index/");
        let updates = [CrateUpdate {
            name: "tool".into(),
            installed: "1.0.0".into(),
            latest: "2.0.0".into(),
            source: first.source.clone(),
        }];

        let installed = [first.clone(), elsewhere.clone()];
        let offered: Vec<_> = outdated(&installed, &updates)
            .map(|(krate, update)| (krate.source.clone(), update.latest.as_str()))
            .collect();
        assert_eq!(offered, [(first.source.clone(), "2.0.0")]);

        // The same name at another version, or from another source, is another install.
        let newer = crate_("tool", "1.1.0", "registry+https://index.crates.io/");
        assert_eq!(outdated(&[elsewhere], &updates).count(), 0);
        assert_eq!(outdated(&[newer], &updates).count(), 0);
    }

    /// Asks the registries over the network: `cargo test -- --ignored`.
    #[test]
    #[ignore = "asks the registries over the network"]
    fn the_registries_are_asked_for_real() {
        let crates = super::super::crates_meta::parse(
            r#"{"installs": {
                "ripgrep 14.1.0 (sparse+https://index.crates.io/)": {"bins": ["rg"]},
                "rsup-no-such-crate-9d1f 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)": {"bins": ["x"]}
            }}"#,
        )
        .unwrap();
        let aliyun = "[source.crates-io]\nreplace-with = 'aliyun'\n[source.aliyun]\nregistry = \"sparse+https://mirrors.aliyun.com/crates.io-index/\"\n";

        let found = check(&crates, Some(&config(aliyun)), None).unwrap();

        assert_eq!(found.checked, 2);
        assert_eq!(found.answered, 1);
        assert_eq!(found.skipped, 0);
        assert_eq!(
            found.updates,
            [CrateUpdate {
                name: "ripgrep".into(),
                installed: "14.1.0".into(),
                latest: found.updates[0].latest.clone(),
                source: CrateSource::Registry("https://index.crates.io/".into()),
            }]
        );
        assert!(
            Version::parse(&found.updates[0].latest).unwrap() > Version::parse("14.1.0").unwrap()
        );
        assert_eq!(found.failed.len(), 1);
        assert_eq!(found.failed[0].0, "rsup-no-such-crate-9d1f");
        assert_eq!(found.failed[0].1, "registry 里没有这个包");
    }
}
