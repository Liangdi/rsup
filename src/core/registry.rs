//! The registries cargo takes a token for: crates.io, and those `[registries.<name>]` defines in
//! the configuration. The tokens are kept in `credentials.toml`.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use toml::Value;
use toml_edit::{DocumentMut, Item, Table, TableLike};

use super::config_toml::{self, Written};
use crate::tr;

/// The crates.io index.
const CRATES_IO_INDEX: &str = "https://index.crates.io/";

/// Where the tokens of crates.io are created and revoked.
pub const CRATES_IO_TOKENS: &str = "https://crates.io/settings/tokens";

/// How a token ends, as far as it is shown.
const TAIL: usize = 4;
/// A token shorter than this is not shown at all.
const TAIL_FROM: usize = 8;

/// The file that holds the tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub path: PathBuf,
    /// Set when the file is the legacy, extension-less `credentials`.
    pub legacy: bool,
    pub content: String,
}

impl Credentials {
    /// The file as a table; `None` when it is not TOML cargo could read.
    pub fn table(&self) -> Option<toml::Table> {
        self.content.parse().ok()
    }

    /// The parser's message when the file is not TOML cargo could read.
    pub fn error(&self) -> Option<String> {
        self.content
            .parse::<toml::Table>()
            .err()
            .map(|error| error.to_string())
    }
}

/// A registry as cargo takes a token for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registry {
    /// `None` for crates.io, else the name `[registries.<name>]` goes by.
    pub name: Option<String>,
    /// Where its index is, without `sparse+` in front and the slash at the end; empty when
    /// nothing says.
    pub index: String,
    pub token: Token,
}

impl Registry {
    /// What the interface calls it: `crates.io`, or the registry's name.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or("crates.io")
    }
}

/// The token saved for a registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// Nothing is saved.
    None,
    /// One in the token file.
    Saved(String),
    /// One in the configuration, where cargo kept tokens before they moved to the token file.
    InConfig(String),
}

impl Token {
    /// The token, when one is saved.
    pub fn saved(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Saved(token) | Self::InConfig(token) => Some(token),
        }
    }

    /// How the token ends, to tell it by: nothing for a token too short to hide anything of.
    pub fn tail(&self) -> String {
        let token = match self {
            Self::None => "",
            Self::Saved(token) | Self::InConfig(token) => token,
        };
        let length = token.chars().count();
        if length < TAIL_FROM {
            return String::new();
        }
        token.chars().skip(length - TAIL).collect()
    }
}

/// The files a change left, each as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// The token file, when it was written.
    pub credentials: Option<Credentials>,
    /// The configuration, when it was written, and where its previous version was kept.
    pub config: Option<Written>,
}

/// Where the tokens are read from and created: `credentials.toml` in the Cargo home.
pub fn credentials_path(cargo_home: &Path) -> PathBuf {
    cargo_home.join("credentials.toml")
}

/// Reads the file that holds the tokens, `credentials.toml` first and then the legacy
/// `credentials`.
///
/// `Ok(None)` means neither file exists.
pub fn load(cargo_home: &Path) -> io::Result<Option<Credentials>> {
    let path = config_toml::cargo_file(cargo_home, "credentials");
    if !path.is_file() {
        return Ok(None);
    }
    let content = fs::read_to_string(&path)?;
    Ok(Some(Credentials {
        legacy: path != credentials_path(cargo_home),
        path,
        content,
    }))
}

/// The token cargo would send to `registry` (`None` is crates.io): the one in the environment,
/// else the one in the token file, else the one the configuration kept before tokens moved out of
/// it. `None` when nothing is saved for it.
///
/// This is what asking a registry over HTTP takes; the interface shows what the files hold, which
/// is what it can change.
pub fn credential(
    registry: Option<&str>,
    credentials: Option<&toml::Table>,
    config: Option<&toml::Table>,
) -> Option<String> {
    if let Some(token) = environment_token(registry) {
        return Some(token);
    }
    [credentials, config]
        .into_iter()
        .flatten()
        .find_map(|table| {
            let token = entry(Some(table), registry)?
                .get("token")
                .and_then(Value::as_str)?
                .trim();
            (!token.is_empty()).then(|| token.to_string())
        })
}

/// The token `CARGO_REGISTRIES_<NAME>_TOKEN` holds, `CARGO_REGISTRY_TOKEN` for crates.io, which
/// cargo puts before the files.
fn environment_token(registry: Option<&str>) -> Option<String> {
    let name = match registry {
        Some(name) => format!(
            "CARGO_REGISTRIES_{}_TOKEN",
            name.to_ascii_uppercase().replace('-', "_")
        ),
        None => "CARGO_REGISTRY_TOKEN".to_string(),
    };
    let token = std::env::var(name).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// The registries that can be logged in to and what is saved for each: crates.io first, then every
/// registry either file names, by name.
pub fn registries(
    credentials: Option<&toml::Table>,
    config: Option<&toml::Table>,
) -> Vec<Registry> {
    let mut names = BTreeSet::new();
    for table in [credentials, config].into_iter().flatten() {
        if let Some(registries) = table.get("registries").and_then(Value::as_table) {
            names.extend(registries.keys().cloned());
        }
    }
    std::iter::once(None)
        .chain(names.iter().map(Some))
        .map(|name: Option<&String>| {
            let registry = name.map(String::as_str);
            Registry {
                name: name.cloned(),
                index: index(credentials, config, registry),
                token: token(credentials, config, registry),
            }
        })
        .collect()
}

/// The token saved for `registry` (`None` is crates.io): the one in the token file, else the one
/// in the configuration.
fn token(
    credentials: Option<&toml::Table>,
    config: Option<&toml::Table>,
    registry: Option<&str>,
) -> Token {
    let saved = |table: Option<&toml::Table>| {
        entry(table, registry)?
            .get("token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
    };
    match saved(credentials) {
        Some(token) => Token::Saved(token),
        None => match saved(config) {
            Some(token) => Token::InConfig(token),
            None => Token::None,
        },
    }
}

/// Where the index of `registry` is as its file says; crates.io has a fixed one.
fn index(
    credentials: Option<&toml::Table>,
    config: Option<&toml::Table>,
    registry: Option<&str>,
) -> String {
    if registry.is_none() {
        return shown(CRATES_IO_INDEX);
    }
    let written = [credentials, config]
        .into_iter()
        .flatten()
        .find_map(|table| {
            entry(Some(table), registry)?
                .get("index")
                .and_then(Value::as_str)
        });
    written.map_or_else(String::new, shown)
}

/// The table a file keeps for `registry`: `[registry]` for crates.io, `[registries.<name>]` for
/// another.
fn entry<'a>(table: Option<&'a toml::Table>, registry: Option<&str>) -> Option<&'a toml::Table> {
    let table = table?;
    match registry {
        None => table.get("registry").and_then(Value::as_table),
        Some(name) => table
            .get("registries")
            .and_then(Value::as_table)?
            .get(name)
            .and_then(Value::as_table),
    }
}

/// An address as a file writes it, without what only cargo needs: `sparse+` or `registry+` in
/// front, the slash at the end.
fn shown(address: &str) -> String {
    let address = address
        .strip_prefix("sparse+")
        .or_else(|| address.strip_prefix("registry+"))
        .unwrap_or(address);
    address.trim_end_matches('/').to_string()
}

/// Says why `token` cannot be saved, when it cannot.
pub fn check_token(token: &str) -> Result<(), String> {
    let token = token.trim();
    if token.is_empty() {
        return Err(tr!("core.registry.token.empty"));
    }
    if token.chars().any(char::is_whitespace) {
        return Err(tr!("core.registry.token.spaces"));
    }
    Ok(())
}

/// Says why a new registry cannot be called `name`, when it cannot: the name is a key of the
/// configuration, and what `--registry` takes.
pub fn check_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(tr!("core.registry.name.empty"));
    }
    // Cargo takes that name for crates.io itself, whatever the configuration says.
    if name == "crates-io" {
        return Err(tr!("core.registry.name.crates_io"));
    }
    let plain = name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '-' || character == '_');
    if !plain {
        return Err(tr!("core.registry.name.chars"));
    }
    Ok(())
}

/// Says why `index` cannot be where a registry is looked up, when it cannot.
pub fn check_index(index: &str) -> Result<(), String> {
    let index = index.trim();
    if index.is_empty() {
        return Err(tr!("core.registry.index.empty"));
    }
    if index.chars().any(char::is_whitespace) {
        return Err(tr!("core.registry.index.spaces"));
    }
    Ok(())
}

/// Saves `token` as the token of `registry` (`None` is crates.io) in the token file. A token kept
/// in the configuration goes, so that the one saved is the one cargo finds.
pub fn save_token(cargo_home: &Path, registry: Option<&str>, token: &str) -> io::Result<Files> {
    // Held until the token file and the configuration are both settled: another change started
    // meanwhile would otherwise read the old files and write over this one.
    let _files = config_toml::lock_files();
    save_token_inner(cargo_home, registry, token)
}

/// The same without taking [`config_toml::lock_files`], for a caller that already holds it.
fn save_token_inner(cargo_home: &Path, registry: Option<&str>, token: &str) -> io::Result<Files> {
    // A broken configuration stops before anything is written.
    let config_path = config_toml::cargo_file(cargo_home, "config");
    let config_content = config_toml::read_or_empty(&config_path)?;
    config_toml::validate(&config_content)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    // Write the new token first: clearing the old one from config.toml before this succeeds could
    // lose it if the token file cannot be written.
    let path = config_toml::cargo_file(cargo_home, "credentials");
    let current = config_toml::read_or_empty(&path)?;
    let mut document = parse(&current)?;
    set(&mut document, registry, token)?;
    let credentials = store(&path, &document.to_string())?;
    let config = config_toml::remove_token_inner(cargo_home, registry)?;
    Ok(Files {
        credentials: Some(credentials),
        config,
    })
}

/// Takes the token of `registry` (`None` is crates.io) out of the token file and out of the
/// configuration. A file that holds none is left as it is.
pub fn remove_token(cargo_home: &Path, registry: Option<&str>) -> io::Result<Files> {
    let _files = config_toml::lock_files();
    remove_token_inner(cargo_home, registry)
}

/// The same without taking [`config_toml::lock_files`], for a caller that already holds it.
fn remove_token_inner(cargo_home: &Path, registry: Option<&str>) -> io::Result<Files> {
    // Read and parse the token file before touching the configuration, so a broken one cannot
    // leave the old token in config.toml deleted.
    let path = config_toml::cargo_file(cargo_home, "credentials");
    let current = config_toml::read_or_empty(&path)?;
    let mut document = parse(&current)?;
    let config = config_toml::remove_token_inner(cargo_home, registry)?;
    let content = match unset(&mut document, registry) {
        Some(content) => content,
        None => {
            return Ok(Files {
                credentials: None,
                config,
            });
        }
    };
    let credentials = store(&path, &content)?;
    Ok(Files {
        credentials: Some(credentials),
        config,
    })
}

/// Defines the registry `name` in the configuration with its index at `index`, and saves `token`
/// for it when there is one.
pub fn add_registry(
    cargo_home: &Path,
    name: &str,
    index: &str,
    token: Option<&str>,
) -> io::Result<Files> {
    let _files = config_toml::lock_files();
    add_registry_inner(cargo_home, name, index, token)
}

/// The same without taking [`config_toml::lock_files`], for a caller that already holds it.
fn add_registry_inner(
    cargo_home: &Path,
    name: &str,
    index: &str,
    token: Option<&str>,
) -> io::Result<Files> {
    if let Some(token) = token {
        check_token(token)
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    }
    let config_path = config_toml::cargo_file(cargo_home, "config");
    let before = match fs::read(&config_path) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let config = config_toml::add_registry_inner(cargo_home, name, index)?;
    let credentials = match token {
        Some(token) => match save_token_inner(cargo_home, Some(name), token) {
            Ok(files) => files.credentials,
            Err(error) => {
                // The registry and its token are one change: when the token cannot be saved, the
                // definition goes back rather than being left behind by a change that failed.
                let _ = config_toml::put_back(&config_path, before.as_deref());
                return Err(error);
            }
        },
        None => None,
    };
    Ok(Files {
        credentials,
        config: Some(config),
    })
}

/// Takes the registry `name` out of the configuration, and its token with it.
pub fn remove_registry(cargo_home: &Path, name: &str) -> io::Result<Files> {
    let _files = config_toml::lock_files();
    remove_registry_inner(cargo_home, name)
}

/// The same without taking [`config_toml::lock_files`], for a caller that already holds it.
fn remove_registry_inner(cargo_home: &Path, name: &str) -> io::Result<Files> {
    let config = config_toml::remove_registry_inner(cargo_home, name)?;
    let removed = remove_token_inner(cargo_home, Some(name))?;
    Ok(Files {
        credentials: removed.credentials,
        config,
    })
}

/// Puts `token` where cargo reads the token of `registry` from: `[registry] token` for crates.io,
/// `[registries.<name>] token` for another.
fn set(document: &mut DocumentMut, registry: Option<&str>, token: &str) -> io::Result<()> {
    let root = document.as_table_mut();
    let table = match registry {
        None => config_toml::table(root, "registry", "registry"),
        Some(name) => {
            config_toml::table(registries_table(root)?, name, &format!("registries.{name}"))
        }
    }
    .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    config_toml::set_string(table, "token", token);
    Ok(())
}

/// Takes the token of `registry` out of `document`, and a table that is left with nothing and no
/// comment with it; the text as it is now, or `None` when there was no token.
fn unset(document: &mut DocumentMut, registry: Option<&str>) -> Option<String> {
    let root = document.as_table_mut();
    let (parent, key) = match registry {
        None => (root as &mut dyn TableLike, "registry"),
        Some(name) => match registries_table(root) {
            Ok(registries) => (registries, name),
            Err(_) => return None,
        },
    };
    match parent.get_mut(key)? {
        Item::Table(table) => {
            table.remove("token")?;
            if uncommented(table) && table.is_empty() {
                parent.remove(key);
            }
        }
        // An inline table is left as it is, empty or not.
        item => {
            item.as_table_like_mut()?.remove("token")?;
        }
    }
    Some(document.to_string())
}

/// Whether nothing is said around a table's header, so that an empty one can go unnoticed.
fn uncommented(table: &Table) -> bool {
    [table.decor().prefix(), table.decor().suffix()]
        .into_iter()
        .flatten()
        .all(|space| !space.as_str().unwrap_or("").contains('#'))
}

/// The table of `[registries.<name>]` tables at the root of `document`, created when it is missing.
fn registries_table(root: &mut Table) -> io::Result<&mut dyn TableLike> {
    root.entry("registries")
        .or_insert_with(|| {
            let mut table = Table::new();
            // A table that only holds subtables goes without a header of its own.
            table.set_implicit(true);
            Item::Table(table)
        })
        .as_table_like_mut()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                tr!("core.registry.not_a_table"),
            )
        })
}

/// The document `content` parses to.
fn parse(content: &str) -> io::Result<DocumentMut> {
    content
        .parse::<DocumentMut>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))
}

/// Writes `content` over the token file at `path`, for its owner alone to read, and interprets it.
fn store(path: &Path, content: &str) -> io::Result<Credentials> {
    config_toml::validate(content)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    // No backup: a copy of the tokens would be one more file to keep from others, and a token is
    // replaced, never restored.
    config_toml::write_new(path, content, private_mode(path))?;
    Ok(Credentials {
        legacy: path.file_name().is_some_and(|name| name == "credentials"),
        path: path.to_path_buf(),
        content: content.to_string(),
    })
}

/// The permissions the token file gets: for its owner alone, as cargo makes it, unless the owner
/// keeps their own file from being written.
#[cfg(unix)]
fn private_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    let owner = fs::metadata(path).map_or(0, |meta| meta.permissions().mode() & 0o600);
    Some(match owner {
        0 | 0o200 => 0o600,
        mode => mode,
    })
}

#[cfg(not(unix))]
fn private_mode(_: &Path) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const CRATES_IO: &str = "[registry]\ntoken = \"crates-io-token-0001\"\n";

    fn table(content: &str) -> toml::Table {
        content.parse().unwrap()
    }

    fn labels(registries: &[Registry]) -> Vec<&str> {
        registries.iter().map(Registry::label).collect()
    }

    #[test]
    fn crates_io_comes_first_and_is_alone_when_nothing_names_another_registry() {
        let found = registries(None, None);
        assert_eq!(labels(&found), ["crates.io"]);
        assert_eq!(found[0].index, "https://index.crates.io");
        assert_eq!(found[0].token, Token::None);

        assert_eq!(
            labels(&registries(Some(&table("[net]\noffline = true\n")), None)),
            ["crates.io"]
        );
    }

    #[test]
    fn a_registry_is_listed_for_either_file_that_names_it() {
        let credentials = table("[registries.r404]\ntoken = \"t\"\n");
        let config = table("[registries.acme]\nindex = \"sparse+https://acme.example.com/\"\n");

        let found = registries(Some(&credentials), Some(&config));

        assert_eq!(labels(&found), ["crates.io", "acme", "r404"]);
        // One only the token file names has no index to show.
        assert_eq!(found[2].index, "");
        assert_eq!(found[1].index, "https://acme.example.com");
        assert_eq!(
            registries(
                None,
                Some(&table(
                    "[registries.acme]\nindex = \"registry+https://acme.example.com/index/\"\n"
                ))
            )[1]
            .index,
            "https://acme.example.com/index"
        );
    }

    #[test]
    fn a_token_is_the_one_in_the_token_file_else_the_one_in_the_configuration() {
        let credentials = table(
            "[registry]\ntoken = \"abcdefgh1234\"\n[registries.acme]\ntoken = \"in-file-9999\"\n",
        );
        let config = table(
            "[registry]\ntoken = \"in-config-8888\"\n[registries.acme]\nindex = \"sparse+https://acme.example.com/\"\ntoken = \"in-config-7777\"\n[registries.legacy]\nindex = \"https://legacy.example.com/\"\ntoken = \"in-config-6666\"\n",
        );
        let found = registries(Some(&credentials), Some(&config));

        assert_eq!(found[0].token, Token::Saved("abcdefgh1234".into()));
        assert_eq!(found[1].token, Token::Saved("in-file-9999".into()));
        assert_eq!(found[2].token, Token::InConfig("in-config-6666".into()));
        assert_eq!(found[2].token.tail(), "6666");
        assert_eq!(Token::None.tail(), "");
        assert_eq!(Token::None.saved(), None);

        let only_config = registries(None, Some(&config));
        assert_eq!(
            only_config[0].token,
            Token::InConfig("in-config-8888".into())
        );
        assert_eq!(only_config[0].token.tail(), "8888");
    }

    #[test]
    fn an_empty_token_in_the_token_file_does_not_hide_one_in_the_configuration() {
        let credentials = table("[registry]\ntoken = \"\"\n[registries.acme]\ntoken = \"  \"\n");
        let config = table(
            "[registry]\ntoken = \"in-config-8888\"\n[registries.acme]\nindex = \"sparse+https://acme.example.com/\"\ntoken = \"in-config-7777\"\n",
        );

        let found = registries(Some(&credentials), Some(&config));

        assert_eq!(found[0].token, Token::InConfig("in-config-8888".into()));
        assert_eq!(found[1].token, Token::InConfig("in-config-7777".into()));
    }

    #[test]
    fn a_short_token_shows_nothing_of_itself_and_a_wrongly_typed_one_is_none() {
        let credentials = table(
            "[registry]\ntoken = \"cio_1\"\n[registries.acme]\ntoken = [\"not\", \"a\", \"string\"]\n",
        );

        let found = registries(Some(&credentials), None);

        assert_eq!(found[0].token, Token::Saved("cio_1".into()));
        assert_eq!(found[0].token.tail(), "");
        assert_eq!(found[1].token, Token::None);
    }

    #[test]
    fn a_token_needs_something_pasted_and_no_whitespace_inside() {
        assert_eq!(check_token(" cio_abc123\n"), Ok(()));
        assert_eq!(check_token("  \n"), Err("请粘贴 token".into()));
        assert_eq!(
            check_token("cio_abc 123"),
            Err("token 里不能有空格或换行，请检查是否粘贴完整".into())
        );
        assert_eq!(check_token("cio_abc\n123"), check_token("cio_abc 123"));
    }

    #[test]
    fn a_registry_is_named_by_what_the_configuration_takes_for_a_key() {
        assert_eq!(check_name(" my-company_1 "), Ok(()));
        assert_eq!(check_name("  "), Err("请填写 registry 的名称".into()));
        for name in ["a.b", "a b", "公司", "a/b", "\"x\""] {
            assert_eq!(
                check_name(name),
                Err("名称只能包含字母、数字、- 和 _，如 my-company".into()),
                "{name:?}"
            );
        }
        assert_eq!(
            check_name(" crates-io "),
            Err("crates-io 就是 crates.io 自己的名字，请换一个名称".into())
        );
        assert_eq!(check_index(" sparse+https://a.example.com/ "), Ok(()));
        assert_eq!(check_index(""), Err("请填写 registry 的索引地址".into()));
        assert_eq!(
            check_index("a\nb"),
            Err("索引地址里不能有空格或换行".into())
        );
    }

    fn temp_cargo_home(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("rsup-registry-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn written_in(home: &Path, file: &str) -> String {
        fs::read_to_string(home.join(file)).unwrap()
    }

    fn names_in(home: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn saving_the_crates_io_token_creates_the_token_file_for_its_owner_alone() {
        let home = temp_cargo_home("create");

        let files = save_token(&home, None, "cio_abcdefgh1234").unwrap();

        assert_eq!(files.config, None);
        assert_eq!(
            files.credentials.as_ref().unwrap().path,
            credentials_path(&home)
        );
        assert!(!files.credentials.as_ref().unwrap().legacy);
        assert_eq!(
            written_in(&home, "credentials.toml"),
            "[registry]\ntoken = \"cio_abcdefgh1234\"\n"
        );
        // No backup is made of the tokens.
        assert_eq!(names_in(&home), ["credentials.toml"]);
        #[cfg(unix)]
        assert_eq!(mode_of(&credentials_path(&home)), 0o600);
        assert_eq!(
            load(&home).unwrap().unwrap().content,
            "[registry]\ntoken = \"cio_abcdefgh1234\"\n"
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn saving_a_private_registry_s_token_leaves_the_rest_of_the_file_as_it_is() {
        let home = temp_cargo_home("private");
        fs::write(credentials_path(&home), CRATES_IO).unwrap();

        save_token(&home, Some("r404"), "r404-abcdefgh1234").unwrap();

        assert_eq!(
            written_in(&home, "credentials.toml"),
            format!("{CRATES_IO}\n[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n")
        );
        assert_eq!(
            registries(Some(&load(&home).unwrap().unwrap().table().unwrap()), None)[1].token,
            Token::Saved("r404-abcdefgh1234".into())
        );

        // Replacing keeps the comment the token carries and the table where it is.
        fs::write(
            credentials_path(&home),
            "# r404\n[registries.r404] # 公司\ntoken = \"old-token-0000\" # 旧\n\n[registry]\ntoken = \"old-crates-0000\"\n",
        )
        .unwrap();
        save_token(&home, Some("r404"), "new-abcdefgh1234").unwrap();
        assert_eq!(
            written_in(&home, "credentials.toml"),
            "# r404\n[registries.r404] # 公司\ntoken = \"new-abcdefgh1234\" # 旧\n\n[registry]\ntoken = \"old-crates-0000\"\n"
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_token_left_in_the_configuration_goes_when_another_is_saved() {
        let home = temp_cargo_home("legacy-save");
        fs::write(home.join("config.toml"), DOCUMENTED).unwrap();
        fs::write(
            credentials_path(&home),
            "[registries.r404]\ntoken = \"old-abcdefgh0000\"\n",
        )
        .unwrap();

        let files = save_token(&home, None, "cio_abcdefgh1234").unwrap();

        assert_eq!(
            written_in(&home, "config.toml"),
            DOCUMENTED.replace(CRATES_IO_TOKEN, "")
        );
        let config = files.config.as_ref().unwrap();
        assert_eq!(
            config.backup.as_deref(),
            Some(home.join("config.toml.bak").as_path())
        );
        assert_eq!(
            fs::read_to_string(config.backup.as_ref().unwrap()).unwrap(),
            DOCUMENTED
        );
        assert_eq!(
            written_in(&home, "credentials.toml"),
            "[registries.r404]\ntoken = \"old-abcdefgh0000\"\n\n[registry]\ntoken = \"cio_abcdefgh1234\"\n"
        );

        // The same for a private registry, whose other settings stay.
        let files = save_token(&home, Some("r404"), "new-abcdefgh1234").unwrap();
        assert_eq!(
            written_in(&home, "config.toml"),
            DOCUMENTED
                .replace(CRATES_IO_TOKEN, "")
                .replace(R404_TOKEN, "")
        );
        assert!(files.config.unwrap().backup.is_some());
        assert_eq!(
            registries(
                Some(&load(&home).unwrap().unwrap().table().unwrap()),
                Some(&table(&written_in(&home, "config.toml")))
            )
            .iter()
            .map(|registry| (registry.label().to_string(), registry.token.clone()))
            .collect::<Vec<_>>(),
            [
                ("crates.io".into(), Token::Saved("cio_abcdefgh1234".into())),
                ("r404".into(), Token::Saved("new-abcdefgh1234".into())),
            ]
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_token_file_keeps_the_permissions_its_owner_gave_it_and_never_gains_readers() {
        let home = temp_cargo_home("modes");
        let path = credentials_path(&home);
        for (before, after) in [
            (0o444, 0o400),
            (0o600, 0o600),
            (0o644, 0o600),
            (0o400, 0o400),
        ] {
            // The round before may have left the file one its owner cannot write.
            let _ = fs::remove_file(&path);
            fs::write(&path, CRATES_IO).unwrap();
            set_mode(&path, before);

            save_token(&home, None, "cio_abcdefgh9999").unwrap();

            assert_eq!(mode_of(&path), after, "mode {before:o}");
            assert_eq!(
                written_in(&home, "credentials.toml"),
                "[registry]\ntoken = \"cio_abcdefgh9999\"\n",
                "mode {before:o}"
            );
        }
        assert_eq!(names_in(&home), ["credentials.toml"]);

        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn while_only_the_legacy_credentials_exists_that_is_the_file_that_changes() {
        let home = temp_cargo_home("legacy-file");
        fs::write(home.join("credentials"), CRATES_IO).unwrap();

        save_token(&home, Some("r404"), "r404-abcdefgh1234").unwrap();

        assert_eq!(names_in(&home), ["credentials"]);
        let loaded = load(&home).unwrap().unwrap();
        assert_eq!(loaded.path, home.join("credentials"));
        assert!(loaded.legacy);
        assert_eq!(
            loaded.content,
            format!("{CRATES_IO}\n[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n")
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn removing_a_token_leaves_nothing_empty_behind_unless_its_header_says_something() {
        let home = temp_cargo_home("remove");

        // Without a token file there is nothing to remove, and none is made.
        let files = remove_token(&home, None).unwrap();
        assert_eq!(
            files,
            Files {
                credentials: None,
                config: None
            }
        );
        assert_eq!(names_in(&home), Vec::<String>::new());

        fs::write(
            credentials_path(&home),
            "# tokens\n\n[registry]\ntoken = \"crates-io-abcdefgh1234\"\n\n[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n\n[registries.acme] # 公司\ntoken = \"acme-abcdefgh1234\"\n",
        )
        .unwrap();

        // The comment above `[registry]` is worth keeping, so the table stays to carry it.
        remove_token(&home, None).unwrap();
        assert_eq!(
            written_in(&home, "credentials.toml"),
            "# tokens\n\n[registry]\n\n[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n\n[registries.acme] # 公司\ntoken = \"acme-abcdefgh1234\"\n"
        );
        assert_eq!(names_in(&home), ["credentials.toml"]);

        // A table whose header says nothing goes whole; one with a comment keeps it.
        remove_token(&home, Some("r404")).unwrap();
        assert_eq!(
            written_in(&home, "credentials.toml"),
            "# tokens\n\n[registry]\n\n[registries.acme] # 公司\ntoken = \"acme-abcdefgh1234\"\n"
        );
        remove_token(&home, Some("acme")).unwrap();
        assert_eq!(
            written_in(&home, "credentials.toml"),
            "# tokens\n\n[registry]\n\n[registries.acme] # 公司\n"
        );

        // What is not there is not written over again.
        let before = fs::read(credentials_path(&home)).unwrap();
        let files = remove_token(&home, Some("acme")).unwrap();
        assert_eq!(files.credentials, None);
        assert_eq!(fs::read(credentials_path(&home)).unwrap(), before);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn removing_a_token_takes_the_one_in_the_configuration_too() {
        let home = temp_cargo_home("remove-legacy");
        fs::write(home.join("config.toml"), DOCUMENTED).unwrap();

        remove_token(&home, Some("r404")).unwrap();

        assert_eq!(
            written_in(&home, "config.toml"),
            DOCUMENTED.replace(R404_TOKEN, "")
        );
        assert_eq!(names_in(&home), ["config.toml", "config.toml.bak"]);

        // With nothing left to take there, the file is not written again.
        let files = remove_token(&home, Some("r404")).unwrap();
        assert_eq!(files.config, None);
        assert_eq!(
            fs::read_to_string(home.join("config.toml.bak")).unwrap(),
            DOCUMENTED
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_token_file_that_is_not_toml_is_refused_and_left_alone() {
        let home = temp_cargo_home("invalid");
        fs::write(credentials_path(&home), "[registry\n").unwrap();

        for error in [
            save_token(&home, None, "cio_abcdefgh1234").unwrap_err(),
            remove_token(&home, None).unwrap_err(),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("TOML parse error"), "{error}");
        }
        assert_eq!(written_in(&home, "credentials.toml"), "[registry\n");
        assert_eq!(names_in(&home), ["credentials.toml"]);

        // A configuration that is not TOML stops a token before anything is written.
        fs::remove_file(credentials_path(&home)).unwrap();
        fs::write(home.join("config.toml"), "[build\n").unwrap();
        assert_eq!(
            save_token(&home, None, "cio_abcdefgh1234")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(names_in(&home), ["config.toml"]);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_failed_token_save_or_removal_keeps_the_old_token_in_the_configuration() {
        let home = temp_cargo_home("broken-credentials");
        fs::write(home.join("config.toml"), DOCUMENTED).unwrap();
        fs::write(credentials_path(&home), "[registry\n").unwrap();

        assert!(save_token(&home, None, "cio_abcdefgh1234").is_err());
        assert_eq!(written_in(&home, "config.toml"), DOCUMENTED);
        assert_eq!(written_in(&home, "credentials.toml"), "[registry\n");

        assert!(remove_token(&home, None).is_err());
        assert_eq!(written_in(&home, "config.toml"), DOCUMENTED);
        assert_eq!(written_in(&home, "credentials.toml"), "[registry\n");

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_registry_is_added_to_the_configuration_with_its_token_unless_there_is_none() {
        let home = temp_cargo_home("add");
        fs::write(home.join("config.toml"), DOCUMENTED).unwrap();

        let files = add_registry(
            &home,
            "acme",
            "sparse+https://acme.example.com/",
            Some("acme-abcdefgh1234"),
        )
        .unwrap();

        // The new table goes beside the other `[registries.*]` tables.
        assert_eq!(
            written_in(&home, "config.toml"),
            DOCUMENTED.replace(
                "\n\n[registry]\n",
                "\n\n[registries.acme]\nindex = \"sparse+https://acme.example.com/\"\n\n[registry]\n"
            )
        );
        assert!(files.config.as_ref().unwrap().backup.is_some());
        assert_eq!(
            written_in(&home, "credentials.toml"),
            "[registries.acme]\ntoken = \"acme-abcdefgh1234\"\n"
        );
        let snapshot = |home: &Path| {
            registries(
                load(home)
                    .unwrap()
                    .as_ref()
                    .and_then(Credentials::table)
                    .as_ref(),
                Some(&table(&written_in(home, "config.toml"))),
            )
        };
        assert_eq!(labels(&snapshot(&home)), ["crates.io", "acme", "r404"]);
        assert_eq!(snapshot(&home)[1].index, "https://acme.example.com");

        // Without a token only the configuration changes.
        let files = add_registry(
            &home,
            "tools",
            "sparse+https://tools.example.com/index/",
            None,
        )
        .unwrap();
        assert!(files.credentials.is_none());
        assert_eq!(snapshot(&home)[3].token, Token::None);

        // Without a configuration file one is made, and the first token file is private.
        let fresh = temp_cargo_home("add-fresh");
        add_registry(
            &fresh,
            "tools",
            "https://tools.example.com/index.git",
            Some("tools-abcdefgh1234"),
        )
        .unwrap();
        assert_eq!(
            written_in(&fresh, "config.toml"),
            "[registries.tools]\nindex = \"https://tools.example.com/index.git\"\n"
        );
        assert_eq!(
            written_in(&fresh, "credentials.toml"),
            "[registries.tools]\ntoken = \"tools-abcdefgh1234\"\n"
        );
        #[cfg(unix)]
        assert_eq!(mode_of(&credentials_path(&fresh)), 0o600);

        fs::remove_dir_all(fresh).unwrap();
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_registry_is_removed_with_all_it_said_and_its_token() {
        let home = temp_cargo_home("remove-registry");
        fs::write(home.join("config.toml"), DOCUMENTED).unwrap();
        fs::write(credentials_path(&home), CRATES_IO).unwrap();
        save_token(&home, Some("r404"), "r404-abcdefgh1234").unwrap();
        save_token(&home, Some("orphan"), "orphan-abcdefgh1234").unwrap();

        // One the configuration does not define: only its token goes.
        let files = remove_registry(&home, "orphan").unwrap();
        assert!(files.config.is_none());
        assert_eq!(
            written_in(&home, "credentials.toml"),
            format!("{CRATES_IO}\n[registries.r404]\ntoken = \"r404-abcdefgh1234\"\n")
        );

        let files = remove_registry(&home, "r404").unwrap();
        assert!(files.config.as_ref().unwrap().backup.is_some());
        assert_eq!(
            written_in(&home, "config.toml"),
            DOCUMENTED.replace(R404_TABLE, "")
        );
        assert_eq!(written_in(&home, "credentials.toml"), CRATES_IO);

        // A configuration that cannot be read is left as it is.
        fs::write(home.join("config.toml"), "[build\n").unwrap();
        assert_eq!(
            remove_registry(&home, "r404").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(written_in(&home, "config.toml"), "[build\n");

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_registry_whose_token_cannot_be_saved_is_not_left_in_the_configuration() {
        let home = temp_cargo_home("add-token-fails");
        fs::write(home.join("config.toml"), DOCUMENTED).unwrap();
        // A directory where the token file goes: saving the token cannot work.
        fs::create_dir_all(home.join("credentials.toml")).unwrap();

        let error = add_registry(
            &home,
            "corp",
            "sparse+https://corp.example/index/",
            Some("corp-token-0001"),
        )
        .unwrap_err();

        assert!(
            error.kind() != io::ErrorKind::InvalidInput,
            "the failure is the token file, not the arguments: {error}"
        );
        assert_eq!(written_in(&home, "config.toml"), DOCUMENTED);
        assert!(!written_in(&home, "config.toml").contains("corp"));
        fs::remove_dir_all(home).unwrap();
    }

    /// A configuration with comments, a registry with a legacy token, and a legacy crates.io token.
    const DOCUMENTED: &str = "# 下载设置\n[source.crates-io]\nreplace-with = 'rsproxy-sparse'\n\n[registries.r404] # 公司\nindex = \"sparse+https://git.example.com/index/\" # 注释\ntoken = \"legacy-r404-0000\"\n\n[registry]\nglobal-credential-providers = [\"cargo:token\"]\ntoken = \"legacy-crates-0000\" # 旧\n\n# 编译设置\n[build]\njobs = 4\n";
    /// The part of [`DOCUMENTED`] that is the `r404` registry.
    const R404_TABLE: &str = "\n[registries.r404] # 公司\nindex = \"sparse+https://git.example.com/index/\" # 注释\ntoken = \"legacy-r404-0000\"\n";
    const R404_TOKEN: &str = "token = \"legacy-r404-0000\"\n";
    const CRATES_IO_TOKEN: &str = "token = \"legacy-crates-0000\" # 旧\n";
}
