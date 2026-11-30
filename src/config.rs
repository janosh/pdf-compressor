use std::env;
use std::fs;
use std::io::IsTerminal;
use std::path::PathBuf;

use crate::{Result, io_err};

/// Environment variable holding the iLovePDF public key. Takes precedence over the config file.
const API_KEY_ENV: &str = "ILOVEPDF_PUBLIC_KEY";

/// `$XDG_CONFIG_HOME/pdf-compressor/api-key`, falling back to `%APPDATA%\...` on Windows and
/// `~/.config/...` elsewhere.
fn config_path() -> Result<PathBuf> {
    let var = |name| env::var_os(name).filter(|val| !val.is_empty());
    let missing = "can't locate config dir: set XDG_CONFIG_HOME";
    let base = match var("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(windows) => PathBuf::from(var("APPDATA").ok_or(missing)?),
        None => PathBuf::from(var("HOME").ok_or(missing)?).join(".config"),
    };
    Ok(base.join("pdf-compressor").join("api-key"))
}

/// Read the API key from `ILOVEPDF_PUBLIC_KEY`, else from the config file.
pub fn api_key() -> Result<String> {
    let env_key = env::var(API_KEY_ENV).unwrap_or_default();
    if !env_key.trim().is_empty() {
        return Ok(env_key.trim().to_owned());
    }
    let path = config_path()?;
    let key = match fs::read_to_string(&path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(io_err(&path)(err)),
        read => read.unwrap_or_default(),
    };
    if key.trim().is_empty() {
        return Err(format!(
            "pdf-compressor needs an iLovePDF public key to access its API. Get one at \
             https://developer.ilovepdf.com/signup, then save it with \
             `pdf-compressor --set-api-key` (prompts for it, writes {}) or set the \
             {API_KEY_ENV} environment variable",
            path.display()
        ));
    }
    Ok(key.trim().to_owned())
}

/// Read one line from stdin, prompting first when it's a terminal. Taking the key as a CLI
/// argument instead would leave it in shell history.
pub fn read_api_key() -> Result<String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprint!("iLovePDF public key: ");
    }
    let mut key = String::new();
    stdin
        .read_line(&mut key)
        .map_err(|err| format!("can't read API key from stdin: {err}"))?;
    Ok(key)
}

/// Validate and persist an API key to `config_path()`. Returns the path written.
pub fn set_api_key(key: &str) -> Result<PathBuf> {
    let key = key.trim();
    if !key.starts_with("project_public_") {
        return Err(format!(
            "invalid API key, must start with 'project_public_', got {key:?}"
        ));
    }
    let path = config_path()?;
    let dir = path.parent().expect("config path has a parent");
    fs::create_dir_all(dir).map_err(io_err(dir))?;
    // create empty, restrict to owner, then write: the key is never world-readable, also
    // when overwriting a file from an older version
    let mut file = fs::File::create(&path).map_err(io_err(&path))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(io_err(&path))?;
    }
    std::io::Write::write_all(&mut file, format!("{key}\n").as_bytes()).map_err(io_err(&path))?;
    Ok(path)
}
