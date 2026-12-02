//! Source-level explicit PostgreSQL URL parser and silent `.pgpass` loader.
//!
//! SQLx's `PgConnectOptions::from_url` emits `tracing::warn!` events containing
//! unrecognized URL parameter values and malformed `.pgpass` lines. Wrapping
//! that call in `tracing::dispatcher::with_default` fails in both `log` bridge
//! modes: `tracing/log-always` still forwards those warnings to `log`, while
//! ordinary `tracing/log` permanently marks a dispatcher as set process-wide
//! and suppresses unrelated caller events afterward. Parsing recognized SQLx
//! settings and `.pgpass` directly suppresses sensitive diagnostics at their
//! source without touching the process's tracing dispatcher.

use std::{
    borrow::Cow,
    fs::File,
    io::{BufRead, BufReader},
    net::IpAddr,
    path::PathBuf,
};

use sqlx::{ConnectOptions, Database, Postgres, postgres::PgConnectOptions};
use url::Url;

fn invalid() -> sqlx::Error {
    sqlx::Error::Configuration("invalid PostgreSQL connection URL".into())
}

pub(super) fn parse(raw: &str) -> Result<PgConnectOptions, sqlx::Error> {
    if let Some(name) = crate::environment::first_variable(|name| {
        matches!(name, b"PGHOSTADDR" | b"PGHOST" | b"PGPORT" | b"PGDATABASE")
    }) {
        return Err(sqlx::Error::Configuration(
            format!(
                "unset {} when selecting a PostgreSQL target by URL",
                name.to_string_lossy()
            )
            .into(),
        ));
    }
    let url = Url::parse(raw).map_err(|_| invalid())?;
    if !url.has_authority() || !Postgres::URL_SCHEMES.contains(&url.scheme()) {
        return Err(invalid());
    }
    let mut parsed = parse_url_without_pgpass(&url)?;
    if parsed.options.get_database().is_none_or(str::is_empty)
        && url.username().is_empty()
        && !parsed.has_query_user
        && crate::environment::first_variable(|name| name == b"PGUSER").is_some()
    {
        return Err(sqlx::Error::Configuration(
            "unset PGUSER or name the database or login in the PostgreSQL URL".into(),
        ));
    }
    if !parsed.has_password {
        if let Some(password) = load_pgpass_password(
            parsed.options.get_host(),
            parsed.options.get_port(),
            parsed.options.get_username(),
            parsed.options.get_database(),
        ) {
            parsed.options = parsed.options.password(&password);
            if parsed.needs_raw_options {
                return parse_cleaned_url(&url, Some(&password));
            }
        } else if parsed.needs_raw_options {
            return Err(invalid());
        }
    } else if parsed.needs_raw_options {
        return parse_cleaned_url(&url, None);
    }
    Ok(parsed.options)
}

struct ParsedUrl {
    options: PgConnectOptions,
    has_password: bool,
    has_query_user: bool,
    needs_raw_options: bool,
}

fn parse_url_without_pgpass(url: &Url) -> Result<ParsedUrl, sqlx::Error> {
    let mut options = PgConnectOptions::new_without_pgpass();
    let mut has_password = crate::environment::variable_os(b"PGPASSWORD")
        .is_some_and(|value| value.into_string().is_ok());
    let mut has_query_user = false;
    let mut needs_raw_options = false;

    if let Some(host) = url.host_str() {
        let decoded = percent_decode(host);
        if decoded.first() == Some(&b'/') {
            let socket = String::from_utf8(decoded).map_err(|_| invalid())?;
            options = options.socket(socket);
        } else {
            options = options.host(host);
        }
    }
    if let Some(port) = url.port() {
        options = options.port(port);
    }
    let username = url.username();
    if !username.is_empty() {
        let decoded = String::from_utf8(percent_decode(username)).map_err(|_| invalid())?;
        options = options.username(&decoded);
    }
    if let Some(password) = url.password() {
        let decoded = String::from_utf8(percent_decode(password)).map_err(|_| invalid())?;
        options = options.password(&decoded);
        has_password = true;
    }
    let path = url.path().trim_start_matches('/');
    if !path.is_empty() {
        let decoded = String::from_utf8(percent_decode(path)).map_err(|_| invalid())?;
        options = options.database(&decoded);
    }
    for (key, value) in url.query_pairs() {
        options = apply_query_pair(
            options,
            &key,
            &value,
            &mut has_password,
            &mut has_query_user,
            &mut needs_raw_options,
        )?;
    }
    Ok(ParsedUrl {
        options,
        has_password,
        has_query_user,
        needs_raw_options,
    })
}

fn apply_query_pair(
    mut options: PgConnectOptions,
    key: &str,
    value: &str,
    has_password: &mut bool,
    has_query_user: &mut bool,
    needs_raw_options: &mut bool,
) -> Result<PgConnectOptions, sqlx::Error> {
    match key {
        "sslmode" | "ssl-mode" => {
            options = options.ssl_mode(value.parse().map_err(|_| invalid())?);
        }
        "sslrootcert" | "ssl-root-cert" | "ssl-ca" => options = options.ssl_root_cert(value),
        "sslcert" | "ssl-cert" => options = options.ssl_client_cert(value),
        "sslkey" | "ssl-key" => options = options.ssl_client_key(value),
        "statement-cache-capacity" => {
            options = options.statement_cache_capacity(value.parse().map_err(|_| invalid())?);
        }
        "host" => {
            if value.starts_with('/') {
                options = options.socket(value);
            } else {
                options = options.host(value);
            }
        }
        "hostaddr" => {
            options = options.hostaddr(value.parse::<IpAddr>().map_err(|_| invalid())?);
        }
        "port" => options = options.port(value.parse().map_err(|_| invalid())?),
        "dbname" => options = options.database(value),
        "user" => {
            options = options.username(value);
            *has_query_user = true;
        }
        "password" => {
            options = options.password(value);
            *has_password = true;
        }
        "application_name" => options = options.application_name(value),
        "options" => match parse_guc_options(value) {
            Some(pairs) if !*needs_raw_options => options = options.options(pairs),
            _ => *needs_raw_options = true,
        },
        key if key.starts_with("options[") => {
            if let Some(name) = key
                .strip_prefix("options[")
                .and_then(|rest| rest.strip_suffix(']'))
            {
                options = options.options([(name, value)]);
            }
        }
        // Silently ignore unrecognized connect parameters instead of emitting
        // SQLx's tracing warning containing the parameter key and value.
        _ => {}
    }
    Ok(options)
}

fn is_recognized_query_key(key: &str) -> bool {
    matches!(
        key,
        "sslmode"
            | "ssl-mode"
            | "sslrootcert"
            | "ssl-root-cert"
            | "ssl-ca"
            | "sslcert"
            | "ssl-cert"
            | "sslkey"
            | "ssl-key"
            | "statement-cache-capacity"
            | "host"
            | "hostaddr"
            | "port"
            | "dbname"
            | "user"
            | "password"
            | "application_name"
            | "options"
    ) || key.starts_with("options[")
}

/// Delegate raw non-GUC `?options=` strings to SQLx only after stripping
/// unrecognized query keys and ensuring a password is already present so
/// neither SQLx's unknown-key warning nor its `.pgpass` warning path can run.
fn parse_cleaned_url(
    url: &Url,
    injected_password: Option<&str>,
) -> Result<PgConnectOptions, sqlx::Error> {
    let mut cleaned = url.clone();
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| is_recognized_query_key(key))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    {
        let mut query = cleaned.query_pairs_mut();
        query.clear();
        for (key, value) in &pairs {
            query.append_pair(key, value);
        }
        if let Some(password) = injected_password {
            query.append_pair("password", password);
        }
    }
    PgConnectOptions::from_url(&cleaned).map_err(|_| invalid())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push((hi << 4) | lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

/// Parse standard PostgreSQL GUC startup options (`-c k=v`, `-ck=v`, `--k=v`)
/// with libpq backslash escaping so passwordless URLs need never invoke
/// `PgConnectOptions::from_url`.
fn parse_guc_options(raw: &str) -> Option<Vec<(String, String)>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = raw.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => word.push(chars.next()?),
            c if c.is_ascii_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            other => word.push(other),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let mut pairs = Vec::new();
    let mut iter = words.into_iter();
    while let Some(token) = iter.next() {
        let setting = if token == "-c" {
            iter.next()?
        } else {
            token
                .strip_prefix("-c")
                .or_else(|| token.strip_prefix("--"))?
                .to_owned()
        };
        let (key, value) = setting.split_once('=')?;
        if key.is_empty() {
            return None;
        }
        pairs.push((key.to_owned(), value.to_owned()));
    }
    Some(pairs)
}

/// Silent `.pgpass` lookup matching `sqlx-postgres 0.9.1`'s file discovery,
/// Linux permission enforcement, wildcard matching, and escape handling without
/// emitting any `tracing` or `log` diagnostics.
fn load_pgpass_password(
    host: &str,
    port: u16,
    username: &str,
    database: Option<&str>,
) -> Option<String> {
    if let Some(file) = crate::environment::variable_os(b"PGPASSFILE")
        && let Some(password) =
            load_password_from_file(PathBuf::from(file), host, port, username, database)
    {
        return Some(password);
    }
    let default_file = crate::environment::home_dir()?.join(".pgpass");
    load_password_from_file(default_file, host, port, username, database)
}

fn load_password_from_file(
    path: PathBuf,
    host: &str,
    port: u16,
    username: &str,
    database: Option<&str>,
) -> Option<String> {
    let file = File::open(&path).ok()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata().ok()?.permissions().mode();
        if mode & 0o77 != 0 {
            return None;
        }
    }
    load_password_from_reader(BufReader::new(file), host, port, username, database)
}

fn load_password_from_reader(
    mut reader: impl BufRead,
    host: &str,
    port: u16,
    username: &str,
    database: Option<&str>,
) -> Option<String> {
    let port_text = port.to_string();
    let database_text = database.unwrap_or_default();
    let mut line = String::new();
    while let Ok(read) = reader.read_line(&mut line) {
        if read == 0 {
            break;
        }
        if !line.starts_with('#') {
            trim_newline(&mut line);
            if let Some(password) =
                load_password_from_line(&line, host, &port_text, username, database_text)
            {
                return Some(password);
            }
        }
        line.clear();
    }
    None
}

fn trim_newline(line: &mut String) {
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
}

fn load_password_from_line(
    mut line: &str,
    host: &str,
    port: &str,
    username: &str,
    database: &str,
) -> Option<String> {
    if matches!(line.trim_end().chars().next(), None | Some('#')) {
        return None;
    }
    let matches = matches_next_field(&mut line, host)?
        && matches_next_field(&mut line, port)?
        && matches_next_field(&mut line, database)?
        && matches_next_field(&mut line, username)?;
    matches.then(|| unescape_password(line))
}

fn matches_next_field(line: &mut &str, expected: &str) -> Option<bool> {
    let field = find_next_field(line)?;
    Some(field == "*" || field == expected)
}

fn find_next_field<'a>(line: &mut &'a str) -> Option<Cow<'a, str>> {
    let mut escaping = false;
    let mut escaped_string: Option<String> = None;
    let mut last_added = 0;
    for (index, character) in line.char_indices() {
        if character == ':' && !escaping {
            let (field, rest) = line.split_at(index);
            *line = &rest[1..];
            return Some(match escaped_string {
                Some(mut owned) => {
                    owned.push_str(&field[last_added..]);
                    Cow::Owned(owned)
                }
                None => Cow::Borrowed(field),
            });
        } else if character == '\\' {
            let owned = escaped_string.get_or_insert_with(String::new);
            if escaping {
                owned.push('\\');
            } else {
                owned.push_str(&line[last_added..index]);
            }
            escaping = !escaping;
            last_added = index + 1;
        } else {
            escaping = false;
        }
    }
    None
}

fn unescape_password(password_escaped: &str) -> String {
    let mut result = String::with_capacity(password_escaped.len());
    let mut chars = password_escaped.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            result.push(character);
        } else if let Some(escaped) = chars.next() {
            result.push(escaped);
        }
    }
    result
}
