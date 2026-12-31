//! Cargo's user-level configuration: `$CARGO_HOME/config.toml`.

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::tr;
use toml::Value;
use toml_edit::{DocumentMut, Item, Table, TableLike};
use url::Url;

/// Serializes every read-change-write of the files rsup keeps in the Cargo home (`config.toml`,
/// `credentials.toml`). Two changes started close together would otherwise each read the old
/// text and the second would write over what the first had just saved.
static FILES: Mutex<()> = Mutex::new(());

/// Held while a change is read, made and written back.
pub(super) fn lock_files() -> MutexGuard<'static, ()> {
    FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A registry mirror rsup recognises by its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mirror {
    Rsproxy,
    Ustc,
    Tuna,
}

impl Mirror {
    pub const ALL: [Mirror; 3] = [Mirror::Rsproxy, Mirror::Ustc, Mirror::Tuna];

    pub fn label(self) -> String {
        match self {
            Self::Rsproxy => tr!("config.mirror.rsproxy"),
            Self::Ustc => tr!("config.mirror.ustc"),
            Self::Tuna => tr!("config.mirror.tuna"),
        }
    }

    fn host(self) -> &'static str {
        match self {
            Self::Rsproxy => "rsproxy.cn",
            Self::Ustc => "mirrors.ustc.edu.cn",
            Self::Tuna => "mirrors.tuna.tsinghua.edu.cn",
        }
    }

    fn by_host(host: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mirror| mirror.host() == host)
    }

    /// The name rsup gives the mirror's `[source.<name>]` table, and the sparse index it serves.
    fn source(self) -> (&'static str, &'static str) {
        match self {
            Self::Rsproxy => ("rsproxy-sparse", "sparse+https://rsproxy.cn/index/"),
            Self::Ustc => (
                "ustc",
                "sparse+https://mirrors.ustc.edu.cn/crates.io-index/",
            ),
            Self::Tuna => (
                "tuna",
                "sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/",
            ),
        }
    }
}

/// The index crates are downloaded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrySource {
    Official,
    Mirror(Mirror),
    /// A `replace-with` source rsup does not recognise: its name in the configuration and its
    /// index URL, when it has one.
    Custom {
        name: String,
        url: String,
    },
    /// The configuration is not valid TOML; this is the parser's message.
    Invalid(String),
}

impl RegistrySource {
    pub fn label(&self) -> String {
        match self {
            Self::Official => tr!("config.source.official"),
            Self::Mirror(mirror) => mirror.label(),
            Self::Custom { name, url } if url.is_empty() => {
                tr!("config.source.custom", name = name)
            }
            Self::Custom { name, url } => {
                tr!("config.source.custom_url", name = name, url = url)
            }
            Self::Invalid(_) => tr!("config.source.invalid"),
        }
    }
}

/// The user-level Cargo configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoConfig {
    pub path: PathBuf,
    /// Set when the file is the legacy, extension-less `config` rather than `config.toml`.
    pub legacy: bool,
    pub content: String,
    pub registry: RegistrySource,
}

impl CargoConfig {
    /// The configuration as a table, for the parts of it read straight from there; `None` when it
    /// is not TOML cargo could read.
    pub fn table(&self) -> Option<toml::Table> {
        self.content.parse().ok()
    }
}

/// Where the configuration is read from and created: `config.toml` in the Cargo home.
pub fn config_path(cargo_home: &Path) -> PathBuf {
    cargo_home.join("config.toml")
}

/// Reads the configuration file, `config.toml` first and then the legacy `config`.
///
/// `Ok(None)` means neither file exists.
pub fn load(cargo_home: &Path) -> io::Result<Option<CargoConfig>> {
    let path = config_path(cargo_home);
    if path.is_file() {
        return read(&path, false).map(Some);
    }
    let legacy = cargo_home.join("config");
    if legacy.is_file() {
        return read(&legacy, true).map(Some);
    }
    Ok(None)
}

fn read(path: &Path, legacy: bool) -> io::Result<CargoConfig> {
    let content = fs::read_to_string(path)?;
    Ok(analyze(path, legacy, content))
}

/// Interprets the text of a configuration file.
pub fn analyze(path: &Path, legacy: bool, content: String) -> CargoConfig {
    let registry = match content.parse::<toml::Table>() {
        Ok(table) => detect_registry(&table),
        Err(error) => RegistrySource::Invalid(error.to_string()),
    };
    CargoConfig {
        path: path.to_path_buf(),
        legacy,
        content,
        registry,
    }
}

/// Works out which index stands in for crates.io, the way cargo resolves
/// `[source.crates-io] replace-with`.
pub fn detect_registry(table: &toml::Table) -> RegistrySource {
    let Some((replacement, url)) = replacement(table) else {
        return RegistrySource::Official;
    };
    let Some(url) = url else {
        return RegistrySource::Custom {
            name: replacement,
            url: String::new(),
        };
    };
    match mirror_serving(&url) {
        Some(mirror) => RegistrySource::Mirror(mirror),
        None => RegistrySource::Custom {
            name: replacement,
            url: url.strip_prefix("sparse+").unwrap_or(&url).to_string(),
        },
    }
}

/// The source that stands in for crates.io: the name `replace-with` gives it, and the index it
/// serves when the configuration says.
///
/// A mirror serves either a sparse index (`registry = "sparse+…"`) or a git one (`git = "…"`).
fn replacement(table: &toml::Table) -> Option<(String, Option<String>)> {
    let source = |name: &str| {
        table
            .get("source")
            .and_then(|sources| sources.get(name))
            .and_then(Value::as_table)
    };
    let replacement = source("crates-io")?
        .get("replace-with")?
        .as_str()?
        .to_string();
    let url = source(&replacement).and_then(|mirror| {
        ["registry", "git"]
            .into_iter()
            .find_map(|key| mirror.get(key))
            .and_then(Value::as_str)
    });
    Some((replacement, url.map(str::to_string)))
}

/// The sparse index that stands in for crates.io, to ask it about a crate directly; `None` unless
/// crates.io is replaced by a sparse index.
pub fn crates_io_index(table: &toml::Table) -> Option<String> {
    let (_, url) = replacement(table)?;
    url?.strip_prefix("sparse+").map(str::to_string)
}

/// The source that stands in for crates.io, by the name `replace-with` gives it; `None` when the
/// configuration does not put one in its place.
pub fn crates_io_source(table: &toml::Table) -> Option<String> {
    replacement(table).map(|(name, _)| name)
}

/// The registry that `[registries.<name>]` puts at `url`: its name, as `cargo install --registry`
/// wants it, and the index it wrote down, `sparse+…` or a git address. `None` when the
/// configuration defines no registry there.
pub fn registry_at<'a>(table: &'a toml::Table, url: &str) -> Option<(&'a str, &'a str)> {
    let url = url.trim_end_matches('/');
    let found = |written: &str| {
        // `sparse+` and `registry+` name the kind of index in front of its address.
        let written = written
            .strip_prefix("sparse+")
            .or_else(|| written.strip_prefix("registry+"))
            .unwrap_or(written);
        written.trim_end_matches('/') == url
    };
    table
        .get("registries")
        .and_then(Value::as_table)?
        .iter()
        .find_map(|(name, registry)| {
            let index = registry.get("index").and_then(Value::as_str)?;
            found(index).then_some((name.as_str(), index))
        })
}

/// The `[source.<name>]` that keeps `url` in its `registry`, with the index it wrote down. `None`
/// when no source does: a `[source]` names an index for replacement, not as a registry
/// `cargo install --registry` knows, but its address is still one a crate can be updated from.
pub fn source_registry_at<'a>(table: &'a toml::Table, url: &str) -> Option<(&'a str, &'a str)> {
    let url = url.trim_end_matches('/');
    let found = |written: &str| {
        let written = written
            .strip_prefix("sparse+")
            .or_else(|| written.strip_prefix("registry+"))
            .unwrap_or(written);
        written.trim_end_matches('/') == url
    };
    table
        .get("source")
        .and_then(Value::as_table)?
        .iter()
        .find_map(|(name, source)| {
            let index = source.get("registry").and_then(Value::as_str)?;
            found(index).then_some((name.as_str(), index))
        })
}

/// The name the configuration keeps the index at `url` under, which is what a token is saved for:
/// `[registries.<name>] index` first, else the `[source.<name>] registry` a `replace-with` points
/// at. `None` when it keeps the index under neither, so nothing says which token it takes.
pub fn name_at<'a>(table: &'a toml::Table, url: &str) -> Option<&'a str> {
    let url = url.trim_end_matches('/');
    let found = |written: &str| {
        let written = written
            .strip_prefix("sparse+")
            .or_else(|| written.strip_prefix("registry+"))
            .unwrap_or(written);
        written.trim_end_matches('/') == url
    };
    let named =
        |index: Option<&'a str>, name: &'a str| index.filter(|index| found(index)).map(|_| name);
    let registry = table
        .get("registries")
        .and_then(Value::as_table)
        .and_then(|registries| {
            registries.iter().find_map(|(name, registry)| {
                let index = registry.get("index").and_then(Value::as_str);
                named(index, name)
            })
        });
    registry.or_else(|| {
        table
            .get("source")
            .and_then(Value::as_table)
            .and_then(|sources| {
                sources.iter().find_map(|(name, source)| {
                    let index = source.get("registry").and_then(Value::as_str);
                    named(index, name)
                })
            })
    })
}

/// The mirror an index URL points at, recognised by its host.
fn mirror_serving(url: &str) -> Option<Mirror> {
    let url = url.strip_prefix("sparse+").unwrap_or(url);
    Url::parse(url).ok()?.host_str().and_then(Mirror::by_host)
}

/// What [`create_initial`] writes: comments only, so the file is valid TOML and changes nothing.
pub fn initial_content() -> String {
    tr!("config.initial_content")
}

/// Creates a `config.toml` holding only [`initial_content`].
///
/// Fails when the file already exists rather than overwriting it.
pub fn create_initial(cargo_home: &Path) -> io::Result<CargoConfig> {
    let _files = lock_files();
    let path = config_path(cargo_home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(initial_content().as_bytes())?;
    read(&path, false)
}

/// Which index stands in for crates.io, as the mirror menu offers the choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Nothing stands in for crates.io.
    Official,
    Mirror(Mirror),
}

impl Choice {
    /// The menu, the official index first.
    pub const ALL: [Choice; 4] = [
        Choice::Official,
        Choice::Mirror(Mirror::Rsproxy),
        Choice::Mirror(Mirror::Ustc),
        Choice::Mirror(Mirror::Tuna),
    ];

    pub fn label(self) -> String {
        match self {
            Self::Official => tr!("config.source.official"),
            Self::Mirror(mirror) => mirror.label(),
        }
    }

    /// The menu entry a configuration already uses, when it is one of them.
    pub fn of(registry: &RegistrySource) -> Option<Self> {
        match registry {
            RegistrySource::Official => Some(Self::Official),
            RegistrySource::Mirror(mirror) => Some(Self::Mirror(*mirror)),
            RegistrySource::Custom { .. } | RegistrySource::Invalid(_) => None,
        }
    }
}

/// A configuration file as just written, and where its previous version was kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub config: CargoConfig,
    /// `None` when the file did not exist before.
    pub backup: Option<PathBuf>,
}

/// The same without taking [`FILES`], for a caller that already holds it.
pub(super) fn add_registry_inner(
    cargo_home: &Path,
    name: &str,
    index: &str,
) -> io::Result<Written> {
    let path = writable_path(cargo_home);
    let current = read_or_empty(&path)?;
    let content = with_registry(&current, name, index)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    store(&path, path != config_path(cargo_home), content)
}

/// The same without taking [`FILES`], for a caller that already holds it.
pub(super) fn remove_registry_inner(cargo_home: &Path, name: &str) -> io::Result<Option<Written>> {
    let path = writable_path(cargo_home);
    let current = read_or_empty(&path)?;
    let content = without_registry(&current, name)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    if content == current {
        return Ok(None);
    }
    store(&path, path != config_path(cargo_home), content).map(Some)
}

/// The same without taking [`FILES`], for a caller that already holds it.
pub(super) fn remove_token_inner(
    cargo_home: &Path,
    registry: Option<&str>,
) -> io::Result<Option<Written>> {
    let path = writable_path(cargo_home);
    let current = read_or_empty(&path)?;
    let content = without_token(&current, registry)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    if content == current {
        return Ok(None);
    }
    store(&path, path != config_path(cargo_home), content).map(Some)
}

/// Switches which index stands in for crates.io and returns the file as it is now.
pub fn switch_registry(cargo_home: &Path, choice: Choice) -> io::Result<Written> {
    let _files = lock_files();
    let path = writable_path(cargo_home);
    let current = read_or_empty(&path)?;
    let content = replace_registry(&current, choice)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    store(&path, path != config_path(cargo_home), content)
}

/// Replaces the configuration file with `content`, which has to be valid TOML.
pub fn save(cargo_home: &Path, content: &str) -> io::Result<Written> {
    let _files = lock_files();
    let path = writable_path(cargo_home);
    store(&path, path != config_path(cargo_home), content.to_string())
}

/// Says why `content` is not TOML cargo could read, when it is not.
pub fn validate(content: &str) -> Result<(), String> {
    content
        .parse::<toml::Table>()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The text of the file at `path`: empty when there is none.
pub(super) fn read_or_empty(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(content),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

/// Checks that `content` is valid TOML, writes it over the file at `path` and interprets it.
fn store(path: &Path, legacy: bool, content: String) -> io::Result<Written> {
    validate(&content).map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    let backup = write_over(path, &content)?;
    Ok(Written {
        config: analyze(path, legacy, content),
        backup,
    })
}

/// Points `[source.crates-io]` at `choice`, leaving every other byte of `content` as it is.
pub fn replace_registry(content: &str, choice: Choice) -> Result<String, String> {
    let mut document = content
        .parse::<DocumentMut>()
        .map_err(|error| error.to_string())?;
    let sources = sub_tables(document.as_table_mut(), "source")?;

    match choice {
        Choice::Official => {
            table(sources, "crates-io", "source.crates-io")?.remove("replace-with");
        }
        Choice::Mirror(mirror) => {
            let (name, index) = mirror.source();
            let source = table(sources, name, &format!("source.{name}"))?;
            // A source names one kind of index: a git (or local) index already written into the
            // table would sit beside the sparse one and cargo would refuse the configuration.
            for key in ["git", "branch", "tag", "rev", "local-registry", "directory"] {
                source.remove(key);
            }
            set_string(source, "registry", index);
            set_string(
                table(sources, "crates-io", "source.crates-io")?,
                "replace-with",
                name,
            );
        }
    }
    Ok(document.to_string())
}

/// `content` with the registry `name` defined at `index`.
pub fn with_registry(content: &str, name: &str, index: &str) -> Result<String, String> {
    let mut document = content
        .parse::<DocumentMut>()
        .map_err(|error| error.to_string())?;
    let registries = sub_tables(document.as_table_mut(), "registries")?;
    set_string(
        table(registries, name, &format!("registries.{name}"))?,
        "index",
        index,
    );
    Ok(document.to_string())
}

/// `content` without the registry `name`: the whole `[registries.<name>]` table goes.
pub fn without_registry(content: &str, name: &str) -> Result<String, String> {
    let mut document = content
        .parse::<DocumentMut>()
        .map_err(|error| error.to_string())?;
    if let Some(registries) = document
        .as_table_mut()
        .get_mut("registries")
        .and_then(Item::as_table_like_mut)
    {
        registries.remove(name);
    }
    Ok(document.to_string())
}

/// `content` without the token that `[registry]`, or `[registries.<name>]` for `Some(name)`, gives.
pub fn without_token(content: &str, registry: Option<&str>) -> Result<String, String> {
    let mut document = content
        .parse::<DocumentMut>()
        .map_err(|error| error.to_string())?;
    let root = document.as_table_mut();
    let table = match registry {
        None => root.get_mut("registry"),
        Some(name) => root
            .get_mut("registries")
            .and_then(|registries| registries.as_table_like_mut())
            .and_then(|registries| registries.get_mut(name)),
    };
    if let Some(table) = table.and_then(Item::as_table_like_mut) {
        table.remove("token");
    }
    Ok(document.to_string())
}

/// The table of subtables called `name` at the root of the configuration, created when it is
/// missing.
fn sub_tables<'a>(root: &'a mut Table, name: &str) -> Result<&'a mut dyn TableLike, String> {
    root.entry(name)
        .or_insert_with(|| {
            let mut table = Table::new();
            // A table that only holds subtables goes without a header of its own.
            table.set_implicit(true);
            Item::Table(table)
        })
        .as_table_like_mut()
        .ok_or_else(|| tr!("core.config.not_a_table", name = name))
}

/// The table called `name` inside `parent`, created when it is missing; `path` is where it lies.
pub(super) fn table<'a>(
    parent: &'a mut dyn TableLike,
    name: &str,
    path: &str,
) -> Result<&'a mut dyn TableLike, String> {
    parent
        .entry(name)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| tr!("core.config.not_a_table", name = path))
}

/// Sets the string at `key` in `table`, keeping the comments a value there already carries, and
/// leaving it alone when it already says `text`.
pub(super) fn set_string(table: &mut dyn TableLike, key: &str, text: &str) {
    if table.get(key).and_then(Item::as_str) == Some(text) {
        return;
    }
    let mut new = toml_edit::Value::from(text);
    if let Some(decor) = table
        .get(key)
        .and_then(Item::as_value)
        .map(|old| old.decor().clone())
    {
        *new.decor_mut() = decor;
    }
    table.insert(key, Item::Value(new));
}

/// The file to change: the one cargo reads, which is the legacy `config` only while there is no
/// `config.toml`.
fn writable_path(cargo_home: &Path) -> PathBuf {
    cargo_file(cargo_home, "config")
}

/// The file cargo reads for `stem`: `<stem>.toml`, or the legacy `<stem>` without its extension
/// while only that one exists.
pub(super) fn cargo_file(cargo_home: &Path, stem: &str) -> PathBuf {
    let path = cargo_home.join(format!("{stem}.toml"));
    if path.is_file() {
        return path;
    }
    let legacy = cargo_home.join(stem);
    if legacy.is_file() { legacy } else { path }
}

/// Where the previous version of the file at `path` is kept.
fn backup_of(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

/// Writes `content` over the file at `path`, after copying what was there to `config.toml.bak`.
fn write_over(path: &Path, content: &str) -> io::Result<Option<PathBuf>> {
    let backup = if path.is_file() {
        let backup = backup_of(path);
        fs::copy(path, &backup)?;
        Some(backup)
    } else {
        None
    };
    // The permissions of the file it replaces are kept: a configuration only its owner could read
    // stays that way.
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o777)
    };
    #[cfg(not(unix))]
    let mode = None;
    write_new(path, content, mode)?;
    Ok(backup)
}

/// Puts back what `path` held before: `before` is its content, or `None` when there was no file.
pub(super) fn put_back(path: &Path, before: Option<&[u8]>) -> io::Result<()> {
    match before {
        Some(content) => write_new(path, &String::from_utf8_lossy(content), None),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

/// Writes `content` to a file beside `path` and moves it into place, so an interrupted write cannot
/// leave half a file behind. `mode` is the permissions the file ends up with, where they can be set.
pub(super) fn write_new(path: &Path, content: &str, mode: Option<u32>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let (temporary, mut file) = create_temporary(path, mode)?;
    let written = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| keep_mode(&temporary, mode));
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

/// A new file beside `path` that no one else has: the name carries the process, a counter and a
/// retry, so a file left behind by a crash under a reused process id does not block the next one.
fn create_temporary(path: &Path, mode: Option<u32>) -> io::Result<(PathBuf, fs::File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let mut attempt = 0;
    loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let temporary = path.with_extension(format!(
            "rsup-{}-{}-{}",
            std::process::id(),
            serial,
            attempt
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::OpenOptionsExt as _;
            // Writable until its text is in, whatever the file is to become.
            options.mode(mode | 0o600);
        }
        #[cfg(not(unix))]
        let _ = mode;
        match options.open(&temporary) {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Gives the file the permissions it is to keep, when they are narrower than it was made with.
#[cfg(unix)]
fn keep_mode(path: &Path, mode: Option<u32>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    match mode {
        Some(mode) => fs::set_permissions(path, fs::Permissions::from_mode(mode)),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn keep_mode(_: &Path, _: Option<u32>) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom(name: &str, url: &str) -> RegistrySource {
        RegistrySource::Custom {
            name: name.to_string(),
            url: url.to_string(),
        }
    }

    fn registry_of(config: &str) -> RegistrySource {
        detect_registry(&config.parse::<toml::Table>().unwrap())
    }

    #[test]
    fn only_toml_cargo_could_read_passes_as_a_file_to_save() {
        assert_eq!(validate(""), Ok(()));
        assert_eq!(
            validate("[source.crates-io]\nreplace-with = 'tuna' # kept\n"),
            Ok(())
        );

        let error = validate("[build\ntarget-dir = \"out\"\n").unwrap_err();
        assert!(error.contains("TOML parse error"), "{error}");
    }

    #[test]
    fn without_source_replacement_crates_come_from_the_official_index() {
        assert_eq!(registry_of(""), RegistrySource::Official);
        assert_eq!(
            registry_of("[net]\noffline = true\n"),
            RegistrySource::Official
        );
        assert_eq!(
            registry_of(
                "[source.rsproxy-sparse]\nregistry = \"sparse+https://rsproxy.cn/index/\"\n"
            ),
            RegistrySource::Official
        );
    }

    #[test]
    fn a_sparse_index_on_a_known_host_is_that_mirror() {
        let config = r#"
[source.crates-io]
replace-with = 'rsproxy-sparse'
[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"
"#;
        assert_eq!(registry_of(config), RegistrySource::Mirror(Mirror::Rsproxy));

        let config = r#"
[source.crates-io]
replace-with = "ustc"
[source.ustc]
registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"
"#;
        assert_eq!(registry_of(config), RegistrySource::Mirror(Mirror::Ustc));
    }

    #[test]
    fn a_git_index_on_a_known_host_is_that_mirror() {
        let config = r#"
[source.crates-io]
replace-with = "tuna"
[source.tuna]
git = "https://mirrors.tuna.tsinghua.edu.cn/git/crates.io-index.git"
"#;
        assert_eq!(registry_of(config), RegistrySource::Mirror(Mirror::Tuna));
    }

    #[test]
    fn an_unrecognised_index_is_a_custom_source() {
        let config = r#"
[source.crates-io]
replace-with = "aliyun"
[source.aliyun]
registry = "sparse+https://mirrors.aliyun.com/crates.io-index/"
"#;
        assert_eq!(
            registry_of(config),
            custom("aliyun", "https://mirrors.aliyun.com/crates.io-index/")
        );
    }

    #[test]
    fn a_lookalike_host_is_not_a_known_mirror() {
        let config = r#"
[source.crates-io]
replace-with = "lookalike"
[source.lookalike]
registry = "sparse+https://rsproxy.cn.example.com/index/"
"#;
        assert_eq!(
            registry_of(config),
            custom("lookalike", "https://rsproxy.cn.example.com/index/")
        );
    }

    #[test]
    fn a_replacement_without_an_index_url_keeps_its_name() {
        let config = r#"
[source.crates-io]
replace-with = "offline"
[source.offline]
local-registry = "/srv/crates"
"#;
        assert_eq!(registry_of(config), custom("offline", ""));
    }

    #[test]
    fn a_replacement_that_is_never_defined_keeps_its_name() {
        assert_eq!(
            registry_of("[source.crates-io]\nreplace-with = \"gone\"\n"),
            custom("gone", "")
        );
    }

    #[test]
    fn a_wrongly_typed_replacement_counts_as_official() {
        assert_eq!(
            registry_of("[source.crates-io]\nreplace-with = 3\n"),
            RegistrySource::Official
        );
    }

    #[test]
    fn other_configuration_beside_the_mirror_survives_the_analysis() {
        let config = r#"
# user comment
[http]
proxy = "http://127.0.0.1:7890"

[source.crates-io]
replace-with = 'rsproxy-sparse'

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"
"#;
        let parsed = analyze(
            Path::new("/srv/cargo/config.toml"),
            false,
            config.to_string(),
        );

        assert_eq!(parsed.registry, RegistrySource::Mirror(Mirror::Rsproxy));
        assert_eq!(parsed.content, config);
        assert!(!parsed.legacy);
    }

    #[test]
    fn invalid_toml_is_reported_in_place_of_a_registry() {
        let parsed = analyze(
            Path::new("/srv/cargo/config.toml"),
            false,
            "[source\n".to_string(),
        );

        let RegistrySource::Invalid(message) = &parsed.registry else {
            panic!(
                "expected an invalid configuration, got {:?}",
                parsed.registry
            )
        };
        assert_eq!(parsed.content, "[source\n");
        assert_eq!(parsed.registry.label(), "配置文件语法错误");
        assert!(!message.is_empty());
    }

    const ALIYUN: &str =
        "\n[source.aliyun]\nregistry = \"sparse+https://mirrors.aliyun.com/crates.io-index/\"\n";

    #[test]
    fn the_sparse_index_behind_crates_io_is_named_only_while_one_replaces_it() {
        let aliyun = format!("[source.crates-io]\nreplace-with = 'aliyun'{ALIYUN}");
        assert_eq!(
            crates_io_index(&aliyun.parse().unwrap()).as_deref(),
            Some("https://mirrors.aliyun.com/crates.io-index/")
        );

        // A source that is defined but not in use does not count.
        assert_eq!(crates_io_index(&ALIYUN.parse().unwrap()), None);
        assert_eq!(
            crates_io_index(&"[net]\noffline = true\n".parse().unwrap()),
            None
        );

        // A git index cannot be asked the way a sparse one is.
        let git = "[source.crates-io]\nreplace-with = 'tuna'\n[source.tuna]\ngit = \"https://mirrors.tuna.tsinghua.edu.cn/git/crates.io-index.git\"\n";
        assert_eq!(crates_io_index(&git.parse().unwrap()), None);
    }

    #[test]
    fn a_registry_is_found_by_the_address_of_its_index_and_only_where_it_is_defined() {
        let config = format!(
            "[registries.rsproxy-sparse]\nindex = \"sparse+https://rsproxy.cn/index/\"\n\
             [registries.company]\nindex = \"https://git.example.com/index\"\n{ALIYUN}"
        );
        let config = config.parse().unwrap();

        assert_eq!(
            registry_at(&config, "https://rsproxy.cn/index/"),
            Some(("rsproxy-sparse", "sparse+https://rsproxy.cn/index/"))
        );
        // A trailing slash on either side does not keep them from being the same index.
        assert_eq!(
            registry_at(&config, "https://rsproxy.cn/index"),
            Some(("rsproxy-sparse", "sparse+https://rsproxy.cn/index/"))
        );
        assert_eq!(
            registry_at(&config, "https://git.example.com/index"),
            Some(("company", "https://git.example.com/index"))
        );
        assert_eq!(
            registry_at(&config, "https://git.example.com/index/"),
            Some(("company", "https://git.example.com/index"))
        );
        // A source replacement is not a registry to install from by name.
        assert_eq!(
            registry_at(&config, "https://mirrors.aliyun.com/crates.io-index/"),
            None
        );
        assert_eq!(
            registry_at(&config, "https://mirrors.ustc.edu.cn/crates.io-index/"),
            None
        );
        assert_eq!(
            registry_at(
                &"[registries.x]\nlocal-registry = \"/srv\"\n"
                    .parse()
                    .unwrap(),
                "/srv"
            ),
            None
        );
    }

    #[test]
    fn the_table_is_the_configuration_whenever_cargo_could_read_it() {
        let parsed = analyze(
            Path::new("/srv/cargo/config.toml"),
            false,
            "[build]\njobs = 2\n".to_string(),
        );
        assert_eq!(
            parsed.table().unwrap()["build"]["jobs"].as_integer(),
            Some(2)
        );

        assert!(
            analyze(
                Path::new("/srv/cargo/config.toml"),
                false,
                "[build\n".to_string()
            )
            .table()
            .is_none()
        );
    }

    #[test]
    fn labels_name_every_source() {
        assert_eq!(RegistrySource::Official.label(), "官方默认源");
        assert_eq!(RegistrySource::Mirror(Mirror::Tuna).label(), "清华 TUNA");
        assert_eq!(custom("aliyun", "").label(), "自定义源（aliyun）");
        assert_eq!(
            custom("aliyun", "https://mirrors.aliyun.com/crates.io-index/").label(),
            "自定义源（aliyun · https://mirrors.aliyun.com/crates.io-index/）"
        );
    }

    fn temp_cargo_home(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("rsup-config-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn without_either_file_there_is_no_configuration() {
        let cargo_home = temp_cargo_home("missing");

        assert_eq!(load(&cargo_home).unwrap(), None);

        fs::remove_dir_all(cargo_home).unwrap();
    }

    #[test]
    fn config_toml_wins_over_the_legacy_config() {
        let cargo_home = temp_cargo_home("both");
        fs::write(config_path(&cargo_home), "").unwrap();
        fs::write(cargo_home.join("config"), "[source.crates-io]\n").unwrap();

        let loaded = load(&cargo_home).unwrap().unwrap();

        assert_eq!(loaded.path, config_path(&cargo_home));
        assert!(!loaded.legacy);

        fs::remove_dir_all(cargo_home).unwrap();
    }

    #[test]
    fn the_legacy_config_is_still_read() {
        let cargo_home = temp_cargo_home("legacy");
        fs::write(cargo_home.join("config"), "").unwrap();

        let loaded = load(&cargo_home).unwrap().unwrap();

        assert_eq!(loaded.path, cargo_home.join("config"));
        assert!(loaded.legacy);

        fs::remove_dir_all(cargo_home).unwrap();
    }

    #[test]
    fn creating_the_initial_file_never_replaces_an_existing_one() {
        let cargo_home = temp_cargo_home("create");
        // The Cargo home itself may not exist yet on a machine without cargo.
        fs::remove_dir_all(&cargo_home).unwrap();

        let created = create_initial(&cargo_home).unwrap();
        assert_eq!(created.path, config_path(&cargo_home));
        assert_eq!(created.content, initial_content());
        assert_eq!(created.registry, RegistrySource::Official);

        fs::write(config_path(&cargo_home), "[build]\njobs = 2\n").unwrap();
        assert!(create_initial(&cargo_home).is_err());
        assert_eq!(
            fs::read_to_string(config_path(&cargo_home)).unwrap(),
            "[build]\njobs = 2\n"
        );

        fs::remove_dir_all(cargo_home).unwrap();
    }

    /// A configuration with comments, other sections and a mirror rsup does not know.
    const DOCUMENTED: &str = r#"# 下载设置
[net]
git-fetch-with-cli = true # 走 git

[source.crates-io]
replace-with = 'aliyun' # 阿里云

[source.aliyun]
registry = "sparse+https://mirrors.aliyun.com/crates.io-index/"

# 编译设置
[build]
jobs = 4

[target.aarch64-apple-darwin]
linker = "ld"
"#;

    const TUNA_TABLE: &str = "\n[source.tuna]\nregistry = \"sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/\"\n";

    #[test]
    fn switching_to_a_mirror_touches_the_replacement_and_adds_the_mirrors_table() {
        let switched = replace_registry(DOCUMENTED, Choice::Mirror(Mirror::Tuna)).unwrap();

        // The new table goes with the other `[source.*]` tables.
        assert_eq!(
            switched,
            DOCUMENTED
                .replacen(
                    "replace-with = 'aliyun' # 阿里云",
                    "replace-with = \"tuna\" # 阿里云",
                    1,
                )
                .replacen(
                    "crates.io-index/\"\n",
                    &format!("crates.io-index/\"\n{TUNA_TABLE}"),
                    1,
                )
        );
        assert_eq!(registry_of(&switched), RegistrySource::Mirror(Mirror::Tuna));
    }

    #[test]
    fn a_mirror_that_is_already_in_use_leaves_the_file_as_it_is() {
        let once = replace_registry(DOCUMENTED, Choice::Mirror(Mirror::Tuna)).unwrap();

        assert_eq!(
            replace_registry(&once, Choice::Mirror(Mirror::Tuna)).unwrap(),
            once
        );
    }

    #[test]
    fn a_mirror_that_is_already_defined_keeps_its_own_definition() {
        let existing = "[source.crates-io]\nreplace-with = 'x'\n[source.rsproxy-sparse] # 字节\nregistry = \"sparse+https://rsproxy.cn/index/\" # 稀疏索引\n";

        let switched = replace_registry(existing, Choice::Mirror(Mirror::Rsproxy)).unwrap();

        assert_eq!(
            switched,
            existing.replace("replace-with = 'x'", "replace-with = \"rsproxy-sparse\"")
        );
    }

    #[test]
    fn switching_a_git_mirror_to_the_sparse_one_leaves_only_the_sparse_index() {
        let git = "[source.crates-io]\nreplace-with = 'tuna'\n\n[source.tuna]\ngit = \"https://mirrors.tuna.tsinghua.edu.cn/git/crates.io-index.git\"\nbranch = \"master\"\n";
        let other = replace_registry(git, Choice::Mirror(Mirror::Rsproxy)).unwrap();
        let switched = replace_registry(&other, Choice::Mirror(Mirror::Tuna)).unwrap();

        let table: toml::Table = switched.parse().unwrap();
        let tuna = table["source"]["tuna"].as_table().unwrap();
        assert_eq!(
            tuna.get("registry").and_then(Value::as_str),
            Some("sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/")
        );
        for gone in ["git", "branch"] {
            assert!(
                !tuna.contains_key(gone),
                "{gone} is still in the source table beside registry, which cargo refuses"
            );
        }
        assert_eq!(registry_of(&switched), RegistrySource::Mirror(Mirror::Tuna));
    }

    #[test]
    fn choosing_the_official_source_removes_only_the_replacement() {
        let switched = replace_registry(DOCUMENTED, Choice::Official).unwrap();

        assert_eq!(
            switched,
            DOCUMENTED.replace("replace-with = 'aliyun' # 阿里云\n", "")
        );
        assert_eq!(registry_of(&switched), RegistrySource::Official);
        // Nothing to remove: the text stays as it is.
        assert_eq!(
            replace_registry(&switched, Choice::Official).unwrap(),
            switched
        );
    }

    #[test]
    fn a_configuration_without_sources_gains_both_tables() {
        let switched =
            replace_registry("[build]\njobs = 2\n", Choice::Mirror(Mirror::Ustc)).unwrap();

        assert!(switched.starts_with("[build]\njobs = 2\n"));
        // The `[source]` table only holds the two subtables, so it gets no header of its own.
        assert!(!switched.contains("[source]\n"));
        assert!(switched.contains("[source.crates-io]\n"));
        assert!(switched.contains("[source.ustc]\n"));
        assert_eq!(registry_of(&switched), RegistrySource::Mirror(Mirror::Ustc));
    }

    #[test]
    fn sources_written_as_inline_tables_can_be_switched_too() {
        let switched = replace_registry(
            "source = { crates-io = { replace-with = \"old\" } }\n",
            Choice::Mirror(Mirror::Rsproxy),
        )
        .unwrap();

        assert_eq!(
            registry_of(&switched),
            RegistrySource::Mirror(Mirror::Rsproxy)
        );
    }

    #[test]
    fn text_that_is_not_valid_toml_is_refused() {
        for content in ["[build\n", "source = \"x\"\n", "source = [1]\n"] {
            assert!(
                replace_registry(content, Choice::Mirror(Mirror::Tuna)).is_err(),
                "{content:?}"
            );
        }
    }

    #[test]
    fn switching_backs_up_the_file_and_reports_what_changed() {
        let home = temp_cargo_home("switch-backup");
        let path = config_path(&home);
        fs::create_dir_all(&home).unwrap();
        fs::write(&path, DOCUMENTED).unwrap();

        let written = switch_registry(&home, Choice::Mirror(Mirror::Rsproxy)).unwrap();

        assert_eq!(
            written.backup.as_deref(),
            Some(path.with_file_name("config.toml.bak").as_path())
        );
        assert_eq!(
            fs::read_to_string(written.backup.unwrap()).unwrap(),
            DOCUMENTED
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            replace_registry(DOCUMENTED, Choice::Mirror(Mirror::Rsproxy)).unwrap()
        );
        assert_eq!(
            written.config.registry,
            RegistrySource::Mirror(Mirror::Rsproxy)
        );
        assert!(!written.config.legacy);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn without_a_configuration_file_switching_creates_one() {
        let home = temp_cargo_home("switch-create");

        let written = switch_registry(&home, Choice::Mirror(Mirror::Tuna)).unwrap();

        assert_eq!(written.backup, None);
        assert_eq!(written.config.path, config_path(&home));
        assert_eq!(
            written.config.registry,
            RegistrySource::Mirror(Mirror::Tuna)
        );
        assert!(!written.config.legacy);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn while_only_the_legacy_config_exists_that_is_the_file_that_changes() {
        let home = temp_cargo_home("switch-legacy");
        let legacy = home.join("config");
        fs::write(&legacy, DOCUMENTED).unwrap();

        let written = switch_registry(&home, Choice::Mirror(Mirror::Tuna)).unwrap();

        assert_eq!(written.config.path, legacy);
        assert!(written.config.legacy);
        assert_eq!(
            written.backup.as_deref(),
            Some(home.join("config.bak").as_path())
        );
        assert!(!config_path(&home).exists());

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn an_invalid_file_is_left_along_with_everything_beside_it() {
        let home = temp_cargo_home("switch-invalid");
        let path = config_path(&home);
        fs::write(&path, "[build\n").unwrap();

        let error = switch_registry(&home, Choice::Mirror(Mirror::Tuna)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_to_string(&path).unwrap(), "[build\n");
        assert_eq!(fs::read_dir(&home).unwrap().count(), 1);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn saving_accepts_only_valid_toml_and_backs_up_what_it_replaces() {
        let home = temp_cargo_home("switch-save");
        let path = config_path(&home);
        fs::write(&path, DOCUMENTED).unwrap();

        let saved = save(&home, "[build]\njobs = 8\n").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "[build]\njobs = 8\n");
        assert_eq!(
            fs::read_to_string(saved.backup.unwrap()).unwrap(),
            DOCUMENTED
        );
        assert_eq!(saved.config.registry, RegistrySource::Official);

        let error = save(&home, "[build]\njobs = \n").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_to_string(&path).unwrap(), "[build]\njobs = 8\n");
        // Only the file and its backup are left behind, not the file written on the way.
        assert_eq!(fs::read_dir(&home).unwrap().count(), 2);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_menu_marks_the_choice_in_use_and_names_every_entry() {
        assert_eq!(
            Choice::ALL.map(Choice::label),
            ["官方默认源", "字节 RsProxy", "中科大 USTC", "清华 TUNA"]
        );
        assert_eq!(
            Choice::of(&RegistrySource::Official),
            Some(Choice::Official)
        );
        assert_eq!(
            Choice::of(&RegistrySource::Mirror(Mirror::Ustc)),
            Some(Choice::Mirror(Mirror::Ustc))
        );
        assert_eq!(Choice::of(&RegistrySource::Invalid("…".into())), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_configuration_only_its_owner_could_read_stays_that_way_when_saved() {
        use std::os::unix::fs::PermissionsExt as _;

        let home = temp_cargo_home("keep-mode");
        let path = config_path(&home);
        fs::write(&path, "[build]\njobs = 4\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        save(&home, "[build]\njobs = 8\n").unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn changes_made_at_the_same_time_do_not_trample_each_other() {
        let home = temp_cargo_home("concurrent-writes");
        let path = config_path(&home);
        fs::write(&path, "[build]\njobs = 4\n").unwrap();

        let threads: Vec<_> = (0..8)
            .map(|worker| {
                let home = home.clone();
                std::thread::spawn(move || {
                    for round in 0..10 {
                        if worker % 2 == 0 {
                            save(
                                &home,
                                &format!("[build]\njobs = {}\n", worker * 100 + round),
                            )
                            .unwrap();
                        } else {
                            switch_registry(&home, Choice::Mirror(Mirror::Rsproxy)).unwrap();
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }

        // Every change was read, made and written whole, and left no temporary file behind.
        fs::read_to_string(&path)
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        let left: Vec<String> = fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("rsup-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        fs::remove_dir_all(home).unwrap();
    }
}
