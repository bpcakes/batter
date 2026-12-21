macro_rules! require {
    ($condition:expr, $message:expr $(,)?) => {{
        let condition: bool = $condition;
        let message: &str = $message;
        condition
            .then_some(())
            .ok_or_else(|| crate::support::fail(message))
    }};
}
use batter::sqlx::verification::CompiledExactRole;
use batter::sqlx::verification::Identifier;
use sqlx::{
    Connection, PgConnection, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{
    fmt::Write as _,
    fs::File,
    io::Read,
    str::FromStr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(crate) type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) fn fail(message: &str) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(std::io::Error::other(message.to_owned()))
}

fn with_cleanup_diagnostics(
    error: Box<dyn std::error::Error + Send + Sync>,
    cleanup: Result,
) -> Box<dyn std::error::Error + Send + Sync> {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => fail(&format!(
            "{error} (the fixture cleanup that followed also failed: {cleanup})"
        )),
    }
}

pub(crate) use require;

pub(crate) fn both(first: Result, second: Result) -> Result {
    match (first, second) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(first), Err(second)) => Err(fail(&format!("{first} (and then: {second})"))),
    }
}

pub(crate) fn limiter_schema(name: &str) -> batter::runlimit::postgres::PostgresSchema {
    batter::runlimit::postgres::PostgresSchema::new(name).expect("fixture schema names are valid")
}

pub(crate) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) async fn exec(connection: &mut PgConnection, statement: String) -> Result {
    sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
        .execute(connection)
        .await
        .map(|_| ())
        .map_err(Into::into)
}

#[derive(Clone)]
pub(crate) struct Names {
    pub(crate) jobs: String,
    pub(crate) quotas: String,
    pub(crate) application: String,
    pub(crate) shadow: String,
    pub(crate) owner: String,
}

impl Names {
    fn new() -> Self {
        let suffix = format!(
            "{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_nanos()
                % 1_000_000_000,
        );
        Self {
            jobs: format!("BatterJobs_{suffix}"),
            quotas: format!("BatterQuotas_{suffix}"),
            application: format!("BatterApp_{suffix}"),
            shadow: format!("BatterShadow_{suffix}"),
            owner: format!("batter_grants_owner_{suffix}"),
        }
    }
}

pub(crate) struct Fixture {
    pub(crate) admin: PgConnection,
    pub(crate) names: Names,
    url: String,
    password: String,
    logins: Vec<String>,
    pools: Vec<PgPool>,
}

impl Fixture {
    pub(crate) async fn create() -> Result<Self> {
        require!(
            std::env::var_os("PGHOSTADDR").is_none(),
            "unset PGHOSTADDR before running live PostgreSQL suites",
        )?;
        let url = std::env::var("BATTER_SQLX_ADMIN_URL").map_err(|_| {
            fail("the grant-composition suite requires BATTER_SQLX_ADMIN_URL, a PostgreSQL superuser connection to a dedicated disposable PostgreSQL 18 cluster")
        })?;
        let mut admin = PgConnection::connect(&url).await?;
        let superuser: bool = sqlx::query_scalar(
            "SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname = session_user",
        )
        .fetch_one(&mut admin)
        .await?;
        require!(
            superuser,
            "BATTER_SQLX_ADMIN_URL must authenticate as a PostgreSQL superuser",
        )?;
        let version: String = sqlx::query_scalar("SHOW server_version_num")
            .fetch_one(&mut admin)
            .await?;
        require!(
            version.parse::<u32>()? / 10_000 == 18,
            "the grant-composition suite is scoped to executed PostgreSQL 18 evidence",
        )?;
        let names = Names::new();
        let mut fixture = Self {
            admin,
            names,
            url,
            password: random_password()?,
            logins: Vec::new(),
            pools: Vec::new(),
        };
        if let Err(error) = fixture.provision().await {
            let cleanup = fixture.cleanup().await;
            return Err(with_cleanup_diagnostics(error, cleanup));
        }
        Ok(fixture)
    }

    async fn provision(&mut self) -> Result {
        let owner = quote(&self.names.owner);
        exec(
            &mut self.admin,
            format!(
                "CREATE ROLE {owner} LOGIN PASSWORD '{}' NOSUPERUSER NOCREATEDB \
                 NOCREATEROLE NOREPLICATION NOBYPASSRLS NOINHERIT",
                self.password
            ),
        )
        .await?;
        for schema in [
            &self.names.jobs,
            &self.names.quotas,
            &self.names.application,
            &self.names.shadow,
        ] {
            exec(
                &mut self.admin,
                format!("CREATE SCHEMA {} AUTHORIZATION {owner}", quote(schema)),
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn login(&mut self, label: &str, role: &CompiledExactRole) -> Result<String> {
        let name = format!("{}_{label}", self.names.owner);
        exec(
            &mut self.admin,
            format!(
                "CREATE ROLE {} LOGIN PASSWORD '{}' NOSUPERUSER NOCREATEDB \
                 NOCREATEROLE NOREPLICATION NOBYPASSRLS NOINHERIT",
                quote(&name),
                self.password
            ),
        )
        .await?;
        self.logins.push(name.clone());
        let database: String = sqlx::query_scalar("SELECT pg_catalog.current_database()")
            .fetch_one(&mut self.admin)
            .await?;
        let rendered = role.grant_plan().render(
            &Identifier::new(name.clone())?,
            Some(&Identifier::new(database)?),
        )?;
        exec(&mut self.admin, rendered).await?;
        Ok(name)
    }

    pub(crate) async fn admin_on(&self, database: &str) -> Result<PgConnection> {
        Ok(
            PgConnection::connect_with(&PgConnectOptions::from_str(&self.url)?.database(database))
                .await?,
        )
    }

    pub(crate) async fn login_on(
        &mut self,
        label: &str,
        role: &CompiledExactRole,
        admin: &mut PgConnection,
        database: &str,
    ) -> Result<String> {
        let name = format!("{}_{label}", self.names.owner);
        exec(
            &mut self.admin,
            format!(
                "CREATE ROLE {} LOGIN PASSWORD '{}' NOSUPERUSER NOCREATEDB \
                 NOCREATEROLE NOREPLICATION NOBYPASSRLS NOINHERIT",
                quote(&name),
                self.password
            ),
        )
        .await?;
        self.logins.push(name.clone());
        let rendered = role.grant_plan().render(
            &Identifier::new(name.clone())?,
            Some(&Identifier::new(database)?),
        )?;
        exec(admin, rendered).await?;
        Ok(name)
    }

    pub(crate) async fn pool_on(&mut self, role: &str, database: &str) -> Result<PgPool> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(20))
            .connect_with(self.options(role)?.database(database))
            .await?;
        self.pools.push(pool.clone());
        Ok(pool)
    }

    pub(crate) async fn pool(&mut self, role: &str, schemas: &[&str]) -> Result<PgPool> {
        let search_path = schemas
            .iter()
            .map(|schema| quote(schema))
            .collect::<Vec<_>>()
            .join(", ");
        let options = PgConnectOptions::from_str(&self.url)?
            .username(role)
            .password(&self.password)
            .options([("search_path", search_path.as_str())]);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(20))
            .connect_with(options)
            .await?;
        self.pools.push(pool.clone());
        Ok(pool)
    }

    pub(crate) fn options(&self, role: &str) -> Result<PgConnectOptions> {
        Ok(PgConnectOptions::from_str(&self.url)?
            .username(role)
            .password(&self.password))
    }

    pub(crate) fn track(&mut self, pool: PgPool) {
        self.pools.push(pool);
    }

    async fn cleanup(&mut self) -> Result {
        let mut first = None;
        for pool in std::mem::take(&mut self.pools) {
            pool.close().await;
        }
        for schema in [
            &self.names.jobs,
            &self.names.quotas,
            &self.names.application,
            &self.names.shadow,
        ] {
            if let Err(error) = exec(
                &mut self.admin,
                format!("DROP SCHEMA IF EXISTS {} CASCADE", quote(schema)),
            )
            .await
            {
                first.get_or_insert(error);
            }
        }
        for role in std::mem::take(&mut self.logins)
            .iter()
            .chain(std::iter::once(&self.names.owner))
        {
            for statement in [
                format!("DROP OWNED BY {}", quote(role)),
                format!("DROP ROLE IF EXISTS {}", quote(role)),
            ] {
                if let Err(error) = exec(&mut self.admin, statement).await {
                    first.get_or_insert(error);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    pub(crate) async fn run<F>(body: F) -> Result
    where
        F: for<'a> AsyncFnOnce(&'a mut Self) -> Result,
    {
        let mut fixture = Self::create().await?;
        let outcome = body(&mut fixture).await;
        let cleanup = fixture.cleanup().await;
        match (outcome, cleanup) {
            (Ok(()), cleanup) => cleanup,
            (Err(error), cleanup) => Err(with_cleanup_diagnostics(error, cleanup)),
        }
    }
}

fn random_password() -> Result<String> {
    let mut bytes = [0_u8; 24];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut password = String::from("batter_grants_pw_");
    for byte in bytes {
        write!(password, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Ok(password)
}

pub(crate) const DENIED: &str = "42501";

pub(crate) async fn require_denied(pool: &PgPool, statement: &str) -> Result {
    let error = sqlx::raw_sql(sqlx::AssertSqlSafe(statement.to_owned()))
        .execute(pool)
        .await
        .err()
        .ok_or_else(|| fail(&format!("forbidden statement was permitted: {statement}")))?;
    require!(
        error
            .as_database_error()
            .and_then(|database| database.code())
            .as_deref()
            == Some(DENIED),
        &format!("forbidden statement failed for another reason: {statement}: {error}"),
    )
}

pub(crate) async fn require_permitted(pool: &PgPool, statement: &str) -> Result {
    sqlx::raw_sql(sqlx::AssertSqlSafe(statement.to_owned()))
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|error| {
            fail(&format!(
                "required statement was refused: {statement}: {error}"
            ))
        })
}

pub(crate) async fn verification(
    pool: &PgPool,
    role: &CompiledExactRole,
) -> Result<batter::sqlx::verification::VerificationReport> {
    let context = batter::operation::OperationOwner::new(Duration::from_secs(60))?.into_context();
    Ok(batter::sqlx::verification::verify(
        pool,
        &context,
        batter::sqlx::verification::VerificationPlan::exact_role(role),
    )
    .await?)
}

pub(crate) async fn require_within_policy(pool: &PgPool, role: &CompiledExactRole) -> Result {
    let report = verification(pool, role).await?;
    require!(
        report.status() == batter::sqlx::verification::VerificationStatus::WithinDeclaredPolicy,
        &format!(
            "a composed role was not satisfied exactly: {report:?} findings {:?}",
            report.findings()
        ),
    )
}

pub(crate) async fn require_violation(pool: &PgPool, role: &CompiledExactRole) -> Result {
    let report = verification(pool, role).await?;
    require!(
        report.status() == batter::sqlx::verification::VerificationStatus::Violations,
        &format!("verification accepted a drifted role: {report:?}"),
    )
}

pub(crate) trait PgAtomicFailure {
    fn into_error(self) -> Box<dyn std::error::Error + Send + Sync>;
}

impl<T, E> PgAtomicFailure for batter::runledger::PgAtomicError<T, E>
where
    T: Send + Sync + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    fn into_error(self) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(AtomicFailure {
            chain: chain(&self),
            source: Box::new(self),
        })
    }
}

#[derive(Debug)]
pub(crate) enum CaseRejection {
    Application(&'static str),
    Native(Box<dyn std::error::Error + Send + Sync>),
}

impl std::fmt::Display for CaseRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Application(reason) => write!(formatter, "the case rejected: {reason}"),
            Self::Native(error) => write!(formatter, "the operation under test failed: {error}"),
        }
    }
}

impl std::error::Error for CaseRejection {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Application(_) => None,
            Self::Native(error) => Some(error.as_ref()),
        }
    }
}

pub(crate) struct AtomicFailure {
    chain: String,
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl std::fmt::Display for AtomicFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.chain)
    }
}

impl std::fmt::Debug for AtomicFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.chain)
    }
}

impl std::error::Error for AtomicFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut rendered = error.to_string();
    let mut cause = error.source();
    while let Some(current) = cause {
        let text = current.to_string();
        if !rendered.ends_with(&text) {
            rendered.push_str(": ");
            rendered.push_str(&text);
        }
        cause = current.source();
    }
    rendered
}
