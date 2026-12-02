//! Source-level explicit PostgreSQL URL parser and silent `.pgpass` loader.
//!
//! SQLx's `PgConnectOptions::from_url` emits `tracing::warn!` events containing
//! unrecognized URL parameter values and malformed `.pgpass` lines. Wrapping
//! that call in `tracing::dispatcher::with_default` fails in both `log` bridge
//! modes: `tracing/log-always` still forwards those warnings to `log`, while
//! ordinary `tracing/log` permanently marks a dispatcher as set process-wide
//! and suppresses unrelated caller events afterward. Filter unrecognized keys
//! before native URL parsing and read the passfile without logging its contents.

use std::{
    borrow::Cow,
    fs::File,
    io::{BufRead, BufReader},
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
    // SQLx applies pgpass at the end of URL parsing. An explicit empty password
    // skips that lookup and is the same value SQLx sends for missing credentials.
    // Keep SQLx in charge of all accepted URL values, including raw startup options.
    let use_passfile = url.password().is_none()
        && !url.query_pairs().any(|(key, _)| key == "password")
        && crate::environment::variable_os(b"PGPASSWORD")
            .and_then(|v| v.into_string().ok())
            .is_none();
    let mut cleaned = url.clone();
    {
        let mut query = cleaned.query_pairs_mut();
        query.clear();
        query.extend_pairs(
            url.query_pairs()
                .filter(|(key, _)| is_recognized_query_key(key)),
        );
        if use_passfile {
            query.append_pair("password", "");
        }
    }
    let mut options = PgConnectOptions::from_url(&cleaned).map_err(|_| invalid())?;
    if options.get_database().is_none_or(str::is_empty)
        && url.username().is_empty()
        && !url.query_pairs().any(|(key, _)| key == "user")
        && crate::environment::first_variable(|name| name == b"PGUSER").is_some()
    {
        return Err(sqlx::Error::Configuration(
            "unset PGUSER or name the database or login in the PostgreSQL URL".into(),
        ));
    }
    if use_passfile
        && let Some(password) = load_pgpass_password(
            options.get_host(),
            options.get_port(),
            options.get_username(),
            options.get_database(),
        )
    {
        options = options.password(&password);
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
