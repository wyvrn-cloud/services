//! Where a service keeps what it keeps: a SQLite file, or a MySQL (or MariaDB)
//! database it is given the address of.
//!
//! A service writes its statements once, in the SQL the two have in common, with
//! numbered parameters (`?1`), and this module says them to whichever it has. What
//! differs is put right here (see [`for_mysql`]); what can't be is kept out of the
//! statements: no `ON CONFLICT`, no two-argument `MIN`/`MAX`, no reading a table in
//! the `VALUES` of an insert into it. The tables themselves are written out for
//! each, since their column types are not alike ([`Schema`]).
//!
//! One connection, behind a lock, for either: a service's store has always been
//! one thing at a time, and several of its methods are several statements that
//! count on nothing coming between them.
//!
//! A deployment says which with `<SERVICE>_DATABASE_URL` or `DATABASE_URL`
//! ([`Location::from_env`]): `mysql://user:password@host:3306/database`. Each
//! service needs a database of its own: their tables share names.
//!
//! **Many stores in one database.** A host of many communities keeps each one's
//! stores apart by naming its tables ([`Location::Shared`]): a database of a MySQL
//! server and a prefix, `"<database>"."<prefix><table>"`, written into each
//! statement as it is said ([`renamed`]). So a statement names a table only where
//! that can find it: after `FROM`, `INTO`, `JOIN`, `UPDATE [OR IGNORE]`, `TABLE [IF
//! NOT EXISTS]` and an index's `ON`, never qualifying a column with its table. Such
//! stores share the server's connections ([`pool`]): one each would be thousands.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use mysql::prelude::Queryable;

mod long_forms;
pub use long_forms::{did_key, is_short_form, long_form_seen};

/// Where a store is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Sqlite(PathBuf),
    /// `mysql://user:password@host:port/database`.
    MySql(String),
    /// Tables named `"<database>"."<prefix><table>"` on the MySQL server at
    /// `server` (`mysql://user:password@host:port`, no database), whose connections
    /// are shared with every other store there: one of many communities kept by one
    /// host. The database is made if it isn't there. Both names are letters, digits
    /// and `_`; the prefix may be empty.
    Shared { server: String, database: String, prefix: String },
}

impl Location {
    /// What the environment says, for the service whose settings start with
    /// `prefix` (`COMMUNITY`): `<prefix>_DATABASE_URL`, else `DATABASE_URL`, else
    /// the SQLite file at `path`. A URL is `mysql://…` (or `mariadb://…`), or
    /// `sqlite://<path>` to say the file another way.
    pub fn from_env(prefix: &str, path: &Path) -> Result<Self> {
        let named = |name: &str| std::env::var(name).ok().map(|url| url.trim().to_string()).filter(|url| !url.is_empty());
        match named(&format!("{prefix}_DATABASE_URL")).or_else(|| named("DATABASE_URL")) {
            Some(url) => Self::parse(&url),
            None => Ok(Self::Sqlite(path.to_path_buf())),
        }
    }

    pub fn parse(url: &str) -> Result<Self> {
        if let Some(rest) = url.strip_prefix("mariadb://") {
            return Ok(Self::MySql(format!("mysql://{rest}")));
        }
        if url.starts_with("mysql://") {
            return Ok(Self::MySql(url.to_string()));
        }
        if let Some(path) = url.strip_prefix("sqlite://").or_else(|| url.strip_prefix("sqlite:")) {
            return Ok(Self::Sqlite(PathBuf::from(path)));
        }
        Err(Error::Other(format!("a database URL starts with mysql://, mariadb:// or sqlite://, and this one doesn't ({})", Self::without_password(url))))
    }

    fn without_password(url: &str) -> String {
        match (url.find("://"), url.rfind('@')) {
            (Some(scheme), Some(at)) if at > scheme => format!("{}…{}", &url[..scheme + 3], &url[at..]),
            _ => url.to_string(),
        }
    }
}

/// As it is safe to print: without the password.
impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(path) => write!(f, "{}", path.display()),
            Self::MySql(url) => write!(f, "{}", Self::without_password(url)),
            Self::Shared { server, database, prefix } => write!(f, "{} {database} ({prefix}…)", Self::without_password(server)),
        }
    }
}

/// A service's tables, written for each kind of database. Every statement is
/// `CREATE … IF NOT EXISTS`: they are run each time the store is opened.
///
/// For MySQL: a column a row is found by is a `VARCHAR` (a `TEXT` can't be a
/// key), and one that holds a DID is [`MYSQL_DID`]. The tables are made
/// case-sensitive, as SQLite's are.
pub struct Schema {
    pub sqlite: &'static str,
    pub mysql: &'static str,
}

/// A MySQL column that holds a DID. DIDs are long (a `did:peer:4` in full runs
/// past a thousand characters) and always ASCII, and an index entry is at most
/// 3072 bytes: so one byte a character, and room for most of that.
pub const MYSQL_DID: &str = "VARCHAR(3000) CHARACTER SET ascii COLLATE ascii_bin";

/// The longest DID a service takes as one, where someone names a DID to it (a
/// member to let in, to ban): a long-form `did:peer:4` grows with its account's
/// devices, past any key's length, and is kept by its short form all the same
/// ([`did_key`]).
pub const LONGEST_DID: usize = 64 * 1024;

/// What follows a MySQL table's columns.
pub const MYSQL_TABLE: &str = "ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin";

/// Every store's: the long form of each `did:peer:4` it keeps by its short form
/// ([`long_forms`]), and which one-time changes to its rows have been made.
const LONG_FORMS_SQLITE: &str = "CREATE TABLE IF NOT EXISTS wyvrn_long_forms (short_form TEXT NOT NULL PRIMARY KEY, long_form TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS wyvrn_migrated (name TEXT NOT NULL PRIMARY KEY)";

fn long_forms_mysql() -> [&'static str; 2] {
    static MYSQL: OnceLock<[String; 2]> = OnceLock::new();
    let [a, b] = MYSQL.get_or_init(|| {
        [
            // A long form is as long as its document: far past a key, and ASCII.
            format!("CREATE TABLE IF NOT EXISTS wyvrn_long_forms (short_form {MYSQL_DID} NOT NULL PRIMARY KEY, long_form MEDIUMTEXT CHARACTER SET ascii COLLATE ascii_bin NOT NULL) {MYSQL_TABLE}"),
            format!("CREATE TABLE IF NOT EXISTS wyvrn_migrated (name VARCHAR(64) NOT NULL PRIMARY KEY) {MYSQL_TABLE}"),
        ]
    });
    [a.as_str(), b.as_str()]
}

/// The store's own tables that aren't the service's: never listed, copied as they are,
/// or emptied with its tables.
const UPKEEP_TABLES: [&str; 3] = ["wyvrn_service", "wyvrn_long_forms", "wyvrn_migrated"];

/// The mark of a store whose long-form `did:peer:4`s have been made short.
const SHORTENED: &str = "did-peer-4-short";
/// The mark of a store given the long forms another store of the same database
/// wrote down for it ([`Db::adopt_long_forms`]).
const ADOPTED: &str = "did-peer-4-long-forms-adopted";

/// A text value read back, as text.
fn row_text(value: &Value) -> Result<String> {
    match value {
        Value::Text(text) => Ok(text.clone()),
        Value::Blob(bytes) => String::from_utf8(bytes.clone()).map_err(|_| Error::Other("not text".into())),
        _ => Err(Error::Other("not text".into())),
    }
}

/// The tables `sql` (a schema) makes, by the names its statements give them.
fn schema_tables(sql: &str) -> Vec<String> {
    let mut tables = Vec::new();
    let mut words = sql.split(|c: char| c.is_whitespace() || c == '(' || c == ';').filter(|word| !word.is_empty()).peekable();
    while let Some(word) = words.next() {
        if word != "TABLE" {
            continue;
        }
        let mut name = words.next();
        if name == Some("IF") {
            words.next();
            words.next();
            name = words.next();
        }
        if let Some(name) = name {
            tables.push(name.trim_matches(['"', '`']).to_string());
        }
    }
    tables
}

#[derive(Debug)]
pub enum Error {
    Sqlite(rusqlite::Error),
    MySql(mysql::Error),
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(err) => write!(f, "{err}"),
            Self::MySql(err) => write!(f, "{err}"),
            Self::Other(text) => write!(f, "{text}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<mysql::Error> for Error {
    fn from(err: mysql::Error) -> Self {
        Self::MySql(err)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A value going into a statement, or come out of one.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Text(String),
    Blob(Vec<u8>),
}

/// What can be a statement's parameter. By reference, so that [`params!`] takes
/// nothing from where it is used.
pub trait ToValue {
    fn to_value(&self) -> Value;
}

impl<T: ToValue + ?Sized> ToValue for &T {
    fn to_value(&self) -> Value {
        (**self).to_value()
    }
}

impl<T: ToValue> ToValue for Option<T> {
    fn to_value(&self) -> Value {
        self.as_ref().map_or(Value::Null, ToValue::to_value)
    }
}

impl ToValue for str {
    fn to_value(&self) -> Value {
        Value::Text(self.to_string())
    }
}

impl ToValue for String {
    fn to_value(&self) -> Value {
        Value::Text(self.clone())
    }
}

impl ToValue for [u8] {
    fn to_value(&self) -> Value {
        Value::Blob(self.to_vec())
    }
}

impl ToValue for Vec<u8> {
    fn to_value(&self) -> Value {
        Value::Blob(self.clone())
    }
}

impl ToValue for bool {
    fn to_value(&self) -> Value {
        Value::Int(i64::from(*self))
    }
}

impl ToValue for i64 {
    fn to_value(&self) -> Value {
        Value::Int(*self)
    }
}

impl ToValue for u32 {
    fn to_value(&self) -> Value {
        Value::Int(i64::from(*self))
    }
}

impl ToValue for Value {
    fn to_value(&self) -> Value {
        self.clone()
    }
}

/// A statement's parameters, in the order they are numbered: `params![did, now]`.
#[macro_export]
macro_rules! params {
    ($($value:expr),* $(,)?) => {
        &[$($crate::db::ToValue::to_value(&$value)),*] as &[$crate::db::Value]
    };
}

/// What a column of a row can be read as.
pub trait FromValue: Sized {
    fn from_value(value: Value) -> Option<Self>;
}

impl FromValue for i64 {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Int(number) => Some(number),
            // MySQL counts some sums in decimals, which arrive written out.
            Value::Text(text) => text.parse().ok(),
            Value::Blob(bytes) => String::from_utf8(bytes).ok()?.parse().ok(),
            Value::Null => None,
        }
    }
}

impl FromValue for u32 {
    fn from_value(value: Value) -> Option<Self> {
        i64::from_value(value).and_then(|number| number.try_into().ok())
    }
}

impl FromValue for bool {
    fn from_value(value: Value) -> Option<Self> {
        i64::from_value(value).map(|number| number != 0)
    }
}

impl FromValue for String {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Text(text) => Some(text),
            Value::Blob(bytes) => String::from_utf8(bytes).ok(),
            _ => None,
        }
    }
}

impl FromValue for Vec<u8> {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Blob(bytes) => Some(bytes),
            Value::Text(text) => Some(text.into_bytes()),
            _ => None,
        }
    }
}

impl<T: FromValue> FromValue for Option<T> {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Null => Some(None),
            value => T::from_value(value).map(Some),
        }
    }
}

/// One row of an answer.
#[derive(Clone)]
pub struct Row(Vec<Value>);

impl Row {
    /// The column at `index`, from 0.
    pub fn get<T: FromValue>(&self, index: usize) -> Result<T> {
        let value = self.0.get(index).cloned().ok_or_else(|| Error::Other(format!("no column {index} in a row of {}", self.0.len())))?;
        T::from_value(value).ok_or_else(|| Error::Other(format!("column {index} is not what was expected of it")))
    }
}

enum Backend {
    Sqlite(rusqlite::Connection),
    MySql(Box<MySql>),
    Pooled(mysql::Pool),
}

struct MySql {
    connection: mysql::Conn,
    options: mysql::Opts,
    used: Instant,
}

/// How many statements this process has said to any database, for measuring what a
/// request costs: each is a round trip to a MySQL server, wherever that is.
static STATEMENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many statements this process has said so far ([`STATEMENTS`]).
pub fn statements_said() -> u64 {
    STATEMENTS.load(std::sync::atomic::Ordering::Relaxed)
}

static TALLYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TALLY: Mutex<std::collections::BTreeMap<String, u64>> = Mutex::new(std::collections::BTreeMap::new());

/// For measuring: from now on (`true`) each statement said is counted by its text,
/// from nothing, until called with `false`; [`statement_tally`] reads the counts.
pub fn tally_statements(on: bool) {
    TALLY.lock().unwrap_or_else(|p| p.into_inner()).clear();
    TALLYING.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Each statement said while tallying, with how many times, most first.
pub fn statement_tally() -> Vec<(String, u64)> {
    let mut tally: Vec<(String, u64)> = TALLY.lock().unwrap_or_else(|p| p.into_inner()).iter().map(|(sql, n)| (sql.clone(), *n)).collect();
    tally.sort_by(|a, b| b.1.cmp(&a.1));
    tally
}

/// A service's database.
pub struct Db {
    backend: Mutex<Backend>,
    naming: Option<Naming>,
    /// What is read from the tables named in [`Db::cache_reads`], kept for a while.
    cache: OnceLock<ReadCache>,
    /// A [`Db::grouped`] going on: everything said is said in its one transaction.
    group: Mutex<Option<Group>>,
    /// Held by whoever is grouping, so that only one does at a time.
    grouping: Mutex<()>,
    /// The long-form `did:peer:4`s written to this store's `wyvrn_long_forms`
    /// ([`long_forms`]).
    long_forms: long_forms::Kept,
}

/// A [`Db::grouped`] going on.
struct Group {
    /// The thread doing it: grouped again there, it is the same group.
    thread: std::thread::ThreadId,
    /// On a shared server, the connection the group's transaction is on, while no
    /// session holds it.
    pinned: Option<mysql::PooledConn>,
    /// For naming savepoints.
    savepoints: u64,
}

/// Answers to queries that read only small tables that seldom change, kept so that
/// a request asking the same thing many times (a setting per member, a member's
/// roles per channel) asks the database once. Each statement is a round trip, and a
/// MySQL server can be far away.
///
/// An answer is kept under its statement and parameters, with the tables it read.
/// Any write this process makes to one of those tables drops it at once; a write by
/// another process (a service's own command line) is seen when it expires. Nothing is
/// kept or read inside a transaction.
struct ReadCache {
    tables: std::collections::HashSet<String>,
    lifetime: Duration,
    answers: Mutex<std::collections::HashMap<String, Kept>>,
}

struct Kept {
    at: Instant,
    tables: Vec<String>,
    outcome: Outcome,
}

/// At most this many answers are kept; past it, all are let go and kept afresh.
const MOST_KEPT: usize = 20_000;

/// The table names a statement reads (each after `FROM` or `JOIN`), lower case.
fn tables_read(sql: &str) -> Vec<String> {
    let words: Vec<&str> = sql.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',').filter(|w| !w.is_empty()).collect();
    let mut tables: Vec<String> = words
        .windows(2)
        .filter(|pair| pair[0].eq_ignore_ascii_case("from") || pair[0].eq_ignore_ascii_case("join"))
        .map(|pair| pair[1].trim_matches(|c| c == '"' || c == '`').to_ascii_lowercase())
        .collect();
    tables.sort();
    tables.dedup();
    tables
}

/// The table a statement that changes something changes; `None` for a query, and
/// `Some("")` for one whose table can't be told (anything kept is let go then).
fn table_written(sql: &str) -> Option<String> {
    let mut words = sql.split_whitespace();
    let first = words.next()?.to_ascii_uppercase();
    let name = |word: Option<&str>| word.unwrap_or_default().trim_matches(|c| c == '"' || c == '`' || c == '(').to_ascii_lowercase();
    match first.as_str() {
        "SELECT" | "WITH" => None,
        "UPDATE" => Some(name(words.next())),
        "INSERT" | "REPLACE" => {
            let mut rest = words.skip_while(|w| !w.eq_ignore_ascii_case("into"));
            rest.next();
            Some(name(rest.next()))
        }
        "DELETE" => {
            let mut rest = words.skip_while(|w| !w.eq_ignore_ascii_case("from"));
            rest.next();
            Some(name(rest.next()))
        }
        _ => Some(String::new()),
    }
}

impl ReadCache {
    /// Where `sql` with `params` would be kept: only a query reading nothing but
    /// tables this cache is for.
    fn key(&self, sql: &str, params: &[Value]) -> Option<(String, Vec<String>)> {
        let tables = tables_read(sql);
        if tables.is_empty() || !tables.iter().all(|table| self.tables.contains(table)) {
            return None;
        }
        Some((format!("{sql}\u{0}{params:?}"), tables))
    }

    fn get(&self, key: &str) -> Option<Outcome> {
        let answers = self.answers.lock().unwrap_or_else(|p| p.into_inner());
        answers.get(key).filter(|kept| kept.at.elapsed() < self.lifetime).map(|kept| kept.outcome.clone())
    }

    fn keep(&self, key: String, tables: Vec<String>, outcome: &Outcome) {
        let mut answers = self.answers.lock().unwrap_or_else(|p| p.into_inner());
        if answers.len() >= MOST_KEPT {
            answers.clear();
        }
        answers.insert(key, Kept { at: Instant::now(), tables, outcome: outcome.clone() });
    }

    /// Lets go of whatever was read from `table` (everything, for `""`).
    fn written(&self, table: &str) {
        let mut answers = self.answers.lock().unwrap_or_else(|p| p.into_inner());
        if table.is_empty() {
            answers.clear();
        } else if self.tables.contains(table) {
            answers.retain(|_, kept| !kept.tables.iter().any(|read| read == table));
        }
    }
}

/// What a store's tables are called where it shares a database (see
/// [`Location::Shared`]): `None`, as they are written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Naming {
    /// The database, said with each table, where connections are shared.
    database: Option<String>,
    prefix: String,
}

/// The database, held: nothing else is said to it until this is dropped.
pub struct Session<'a> {
    backend: MutexGuard<'a, Backend>,
    naming: Option<&'a Naming>,
    cache: Option<&'a ReadCache>,
    /// A shared connection, taken at the first statement and given back with the session.
    pooled: Option<mysql::PooledConn>,
    in_transaction: bool,
    /// The group going on, if one is ([`Db::grouped`]).
    group: Option<&'a Mutex<Option<Group>>>,
    long_forms: &'a long_forms::Kept,
    /// Parameters said as they are, and answers read as they are: no `did:peer:4`
    /// shortened or made long again ([`long_forms`]). For the store's own upkeep.
    raw: bool,
}

impl Drop for Session<'_> {
    /// A grouped session's shared connection goes back to the group, not the pool.
    fn drop(&mut self) {
        if let (Some(group), Some(connection)) = (self.group, self.pooled.take()) {
            match group.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                Some(group) => group.pinned = Some(connection),
                None => drop(connection),
            }
        }
    }
}

/// How long a MySQL connection is left before it is asked whether it is still there.
const CHECK_AFTER: Duration = Duration::from_secs(30);

impl Db {
    /// Opens the store at `location` and makes `schema`'s tables in it. `service`
    /// is the name the store is marked with: a MySQL database is one service's,
    /// and another's is refused rather than written into.
    pub fn open(location: &Location, schema: &Schema, service: &str) -> Result<Self> {
        match location {
            Location::Sqlite(path) => {
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent).map_err(|err| Error::Other(format!("making {}: {err}", parent.display())))?;
                }
                Self::sqlite(rusqlite::Connection::open(path)?, schema, None)
            }
            Location::MySql(url) => Self::mysql(mysql_options(url)?, schema, service),
            Location::Shared { server, database, prefix } => Self::shared(server, database, prefix, schema, service),
        }
    }

    /// A store that lasts as long as it is held: for tests. In memory, unless
    /// `WYVRN_TEST_DATABASE_URL` names a MySQL server: then a database of its own
    /// there, made for it and left behind, so that the same tests can be run
    /// against the real thing.
    ///
    /// `WYVRN_TEST_TABLE_PREFIX` names its tables with that prefix, as a host of
    /// many communities does (on MySQL, in a database shared by the tests that
    /// run at once): every store's tests run so find a statement that names a
    /// table where the prefix can't be written in.
    pub fn scratch(schema: &Schema) -> Result<Self> {
        let prefix = std::env::var("WYVRN_TEST_TABLE_PREFIX").ok().filter(|prefix| !prefix.is_empty());
        match std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty()) {
            None => {
                let naming = prefix.map(|prefix| Naming { database: None, prefix: format!("{prefix}{}_", scratch_name()) });
                Self::sqlite(rusqlite::Connection::open_in_memory()?, schema, naming)
            }
            Some(url) => {
                let Location::MySql(url) = Location::parse(&url)? else {
                    return Err(Error::Other("WYVRN_TEST_DATABASE_URL is for a MySQL server".into()));
                };
                if let Some(prefix) = prefix {
                    let server = mysql_options(&url)?;
                    let server = mysql::OptsBuilder::from_opts(server).db_name(None::<String>);
                    return Self::shared_with(server.into(), "wyvrn_test_shared", &format!("{prefix}{}_", scratch_name()), schema, "test");
                }
                let server = mysql_options(&url)?;
                let name = format!("wyvrn_test_{}", scratch_name());
                let mut connection = mysql::Conn::new(server.clone())?;
                connection.query_drop(format!("CREATE DATABASE {name}"))?;
                let options = mysql::OptsBuilder::from_opts(server).db_name(Some(name));
                Self::mysql(options.into(), schema, "test")
            }
        }
    }

    fn sqlite(connection: rusqlite::Connection, schema: &Schema, naming: Option<Naming>) -> Result<Self> {
        // A service's own commands (`members`, `add`, …) open the same file while
        // the server has it open.
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        match &naming {
            None => connection.execute_batch(schema.sqlite)?,
            Some(naming) => connection.execute_batch(&renamed(schema.sqlite, naming))?,
        }
        let db = Self { backend: Mutex::new(Backend::Sqlite(connection)), naming, cache: OnceLock::new(), group: Mutex::new(None), grouping: Mutex::new(()), long_forms: Default::default() };
        {
            let mut session = db.lock();
            session.plainly(LONG_FORMS_SQLITE)?;
            session.keep_long_forms_short(None)?;
        }
        Ok(db)
    }

    fn mysql(options: mysql::Opts, schema: &Schema, service: &str) -> Result<Self> {
        let connection = mysql_connection(&options)?;
        let db = Self { backend: Mutex::new(Backend::MySql(Box::new(MySql { connection, options, used: Instant::now() }))), naming: None, cache: OnceLock::new(), group: Mutex::new(None), grouping: Mutex::new(()), long_forms: Default::default() };
        db.made(schema, service)?;
        Ok(db)
    }

    fn shared(server: &str, database: &str, prefix: &str, schema: &Schema, service: &str) -> Result<Self> {
        let options = mysql_options(server)?;
        if options.get_db_name().is_some() {
            return Err(Error::Other(format!("a shared server's URL names no database, and this one does ({})", Location::without_password(server))));
        }
        Self::shared_with(options, database, prefix, schema, service)
    }

    fn shared_with(server: mysql::Opts, database: &str, prefix: &str, schema: &Schema, service: &str) -> Result<Self> {
        let plain = |name: &str| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if database.is_empty() || !plain(database) || !plain(prefix) {
            return Err(Error::Other(format!("a database and a table prefix are letters, digits and _ ({database:?}, {prefix:?})")));
        }
        let pool = pool(server)?;
        // Said again on another connection if the one taken has gone (after the
        // server restarted, every one kept has), as any statement is.
        let mut tries = 0;
        loop {
            match pool.get_conn().and_then(|mut connection| connection.query_drop(format!("CREATE DATABASE IF NOT EXISTS \"{database}\""))).map_err(Error::from) {
                Err(error) if gone(&error) && tries + 1 < TRIES => tries += 1,
                done => break done?,
            }
        }
        let naming = Naming { database: Some(database.to_string()), prefix: prefix.to_string() };
        let db = Self { backend: Mutex::new(Backend::Pooled(pool)), naming: Some(naming), cache: OnceLock::new(), group: Mutex::new(None), grouping: Mutex::new(()), long_forms: Default::default() };
        db.made(schema, service)?;
        Ok(db)
    }

    /// Makes a MySQL store's tables, and marks it as `service`'s: two services'
    /// tables share names, and not columns, so one started on another's would fail
    /// at its first question.
    ///
    /// MySQL has no `CREATE INDEX IF NOT EXISTS`: a schema may say it all the same,
    /// as SQLite does, and here it is made only if the table hasn't one by that name
    /// already. So an index added to a schema is made on the tables a server already
    /// has, the next time it starts.
    fn made(&self, schema: &Schema, service: &str) -> Result<()> {
        /// MySQL's "Duplicate key name": the index is there already.
        const INDEX_THERE: u16 = 1061;
        let mut session = self.lock();
        for statement in schema.mysql.split(';').map(str::trim).filter(|statement| !statement.is_empty()) {
            let code = statement.lines().map(str::trim).skip_while(|line| line.is_empty() || line.starts_with("--")).collect::<Vec<_>>().join("\n");
            match code.strip_prefix("CREATE INDEX IF NOT EXISTS ") {
                Some(index) => match session.plainly(&format!("CREATE INDEX {index}")) {
                    Err(Error::MySql(mysql::Error::MySqlError(err))) if err.code == INDEX_THERE => {}
                    said => said?,
                },
                None => session.plainly(statement)?,
            }
        }
        session.plainly(&format!("CREATE TABLE IF NOT EXISTS wyvrn_service (service VARCHAR(64) NOT NULL PRIMARY KEY) {MYSQL_TABLE}"))?;
        let owner: Option<String> = session.query_row("SELECT service FROM wyvrn_service LIMIT 1", &[], |row| row.get(0))?;
        match owner {
            None => {
                session.execute("INSERT INTO wyvrn_service (service) VALUES (?1)", params![service])?;
            }
            Some(owner) if owner == service => {}
            Some(owner) => {
                return Err(Error::Other(format!(
                    "this database is {owner}'s, and this is {service}: each service needs a database of its own (a different name at the end of its DATABASE_URL), or tables of its own (a different prefix)"
                )))
            }
        }
        for statement in long_forms_mysql() {
            session.plainly(statement)?;
        }
        // A store said to have a database of its own may share it all the same: a
        // community host's registry sits beside every community's tables, each
        // under its prefix (`Location::Shared`). Its rows are its schema's tables'
        // alone: had it made short what is in the others', it would have written
        // their long forms down in its own table, not theirs, and they would have
        // had short forms whose long form they never knew.
        let own = session.naming.is_none().then(|| schema_tables(schema.mysql));
        session.keep_long_forms_short(own.as_deref())?;
        Ok(())
    }

    /// The long-form `did:peer:4`s this store held before it kept them short, and
    /// couldn't shorten where they were: a row of the short form was there already
    /// (whoever it is wrote under both). `(long, short)`, found as the store was
    /// opened the first time since; for the service to bring together as it knows
    /// how, saying both as they are ([`Session::as_they_are`]). Empty once seen.
    /// Every long form `other` wrote down, written down here too, once for this
    /// store (marked, as the shortening is): for stores whose short forms another
    /// store's shortening left without their long form (a community host's
    /// registry, before it kept to its own tables). Each is one DID's, whichever
    /// store holds it, so holding more than its rows name is no harm. How many
    /// were new here.
    pub fn adopt_long_forms(&self, other: &Db) -> Result<usize> {
        let mut session = self.lock();
        if session.query_row("SELECT 1 FROM wyvrn_migrated WHERE name = ?1", &[Value::Text(ADOPTED.into())], |_| Ok(()))?.is_some() {
            return Ok(0);
        }
        let (_, rows) = other.lock().dump("wyvrn_long_forms")?;
        session.as_they_are(|session| session.transaction(|session| {
            let mut added = 0;
            for row in &rows {
                added += session.execute("INSERT OR IGNORE INTO wyvrn_long_forms (short_form, long_form) VALUES (?1, ?2)", row)?;
            }
            session.execute("INSERT OR IGNORE INTO wyvrn_migrated (name) VALUES (?1)", &[Value::Text(ADOPTED.into())])?;
            Ok::<_, Error>(added)
        }))
        .inspect(|_| {
            for row in &rows {
                if let (Ok(short), Ok(long)) = (row_text(&row[0]), row_text(&row[1])) {
                    self.long_forms.forget_unknown(&short);
                    long_forms::hold(&short, &long);
                }
            }
        })
    }

    /// Writes `long` (a long-form `did:peer:4`) down here, if it isn't already:
    /// what any statement naming it does, for a caller that has a DID to learn
    /// and nothing to say with it.
    pub fn learn_long_form(&self, long: &str) -> Result<()> {
        if long_forms::shortened(long).is_some() {
            self.lock().query("SELECT 1 FROM wyvrn_long_forms WHERE short_form = ?1", &[Value::Text(long.to_string())], |_| Ok(()))?;
        }
        Ok(())
    }

    pub fn long_forms_left(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.long_forms.left.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Holds the database: what is said through the session is said with nothing
    /// from anywhere else in this process between.
    pub fn lock(&self) -> Session<'_> {
        let backend = self.backend.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let grouped = self.group.lock().unwrap_or_else(|p| p.into_inner()).is_some();
        Session {
            backend,
            naming: self.naming.as_ref(),
            cache: self.cache.get(),
            pooled: None,
            in_transaction: grouped,
            group: grouped.then_some(&self.group),
            long_forms: &self.long_forms,
            raw: false,
        }
    }

    /// Does `work`, everything it says to the database (and anything else in this
    /// process says meanwhile) in one transaction, committed at the end: one write
    /// to disk, not one a statement. For work saying many hundreds of statements,
    /// each of which would otherwise be committed, and so written to disk, by
    /// itself. A [`Session::transaction`] in it is a savepoint, still all or
    /// nothing. Not all or nothing itself: should `work` fail, what it said until
    /// then is kept, as it would have been without grouping. Grouped again within
    /// `work`, it is the same group; meanwhile, another thread grouping waits.
    pub fn grouped<T, E: From<Error>>(&self, work: impl FnOnce() -> std::result::Result<T, E>) -> std::result::Result<T, E> {
        let me = std::thread::current().id();
        if self.group.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(|group| group.thread == me) {
            return work();
        }
        let _gate = self.grouping.lock().unwrap_or_else(|p| p.into_inner());
        {
            let mut session = self.lock();
            session.plainly(match &*session.backend {
                Backend::Sqlite(_) => "BEGIN IMMEDIATE",
                Backend::MySql(_) | Backend::Pooled(_) => "START TRANSACTION",
            })?;
            // Made while the database is held: whoever holds it next is in the group.
            *self.group.lock().unwrap_or_else(|p| p.into_inner()) = Some(Group { thread: me, pinned: session.pooled.take(), savepoints: 0 });
        }
        let done = work();
        let mut session = self.lock();
        let ended = session.plainly("COMMIT");
        // Ended: its connection goes back to the pool with the session.
        session.group = None;
        if let Some(group) = self.group.lock().unwrap_or_else(|p| p.into_inner()).take() {
            if session.pooled.is_none() {
                session.pooled = group.pinned;
            }
        }
        session.in_transaction = false;
        drop(session);
        let value = done?;
        ended?;
        Ok(value)
    }

    /// From now on, answers to queries that read only `tables` (as the schema names
    /// them, without a prefix) are kept for `lifetime` ([`ReadCache`]). For small
    /// tables that seldom change: settings, roles, who is who. Said once; later calls
    /// change nothing.
    pub fn cache_reads(&self, tables: &[&str], lifetime: Duration) {
        let _ = self.cache.set(ReadCache {
            tables: tables.iter().map(|table| table.to_ascii_lowercase()).collect(),
            lifetime,
            answers: Mutex::new(std::collections::HashMap::new()),
        });
    }
}

/// The connections to the MySQL server `server` names, shared by every store
/// there that shares them ([`Location::Shared`]). At most
/// `WYVRN_MYSQL_CONNECTIONS` (64) at once; a store waits for one past that.
fn pool(server: mysql::Opts) -> Result<mysql::Pool> {
    static POOLS: OnceLock<Mutex<HashMap<String, mysql::Pool>>> = OnceLock::new();
    let mut pools = POOLS.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // (Known by everything in it: `Opts` can't be a key itself. Never printed.)
    let key = format!("{server:?}");
    if let Some(pool) = pools.get(&key) {
        return Ok(pool.clone());
    }
    let most = std::env::var("WYVRN_MYSQL_CONNECTIONS").ok().and_then(|n| n.parse().ok()).filter(|&n: &usize| n > 0).unwrap_or(64);
    let constraints = mysql::PoolConstraints::new(0, most).ok_or_else(|| Error::Other("WYVRN_MYSQL_CONNECTIONS can't be used".into()))?;
    // Nothing a store does outlives its session (a transaction is ended in it), so
    // a connection goes back as it is: resetting it would undo what `init` set.
    // Not asked whether it is there each time it is taken: one that has gone is
    // found by the statement, and said again on another (Session::say).
    let options = mysql::OptsBuilder::from_opts(server)
        .init(SESSION.to_vec())
        .pool_opts(mysql::PoolOpts::default().with_constraints(constraints).with_reset_connection(false).with_check_health(false));
    let pool = mysql::Pool::new(options)?;
    pools.insert(key, pool.clone());
    Ok(pool)
}

/// What [`copy_store`] copied: each table, and how many rows.
pub type Copied = Vec<(String, usize)>;

/// Copies the store at `from` into the same store at `to`, whose tables have to
/// be made already (by opening it as its service does) and be empty: every table
/// of `from`'s own but those in `skip`, row for row. `service` is whose store it is.
/// Text stays text and bytes bytes between kinds of database, by what each column
/// is. One transaction at `to`: a copy that fails leaves nothing there.
pub fn copy_store(from: &Location, to: &Location, service: &str, skip: &[&str]) -> Result<Copied> {
    copy_tables(from, to, service, skip, false)
}

/// As [`copy_store`], but only the tables `to` has: for a store `from` shares its
/// database with others' (a service whose stores all went to one database), whose
/// tables aren't this store's to copy.
pub fn copy_store_held(from: &Location, to: &Location, service: &str, skip: &[&str]) -> Result<Copied> {
    copy_tables(from, to, service, skip, true)
}

/// Empties `tables` of the store at `to`, in one transaction: undoing a copy
/// ([`copy_store`]) that a later step of the same move didn't get past, so that
/// trying again finds them empty.
pub fn empty_tables(to: &Location, service: &str, tables: &[String]) -> Result<()> {
    const NOTHING: Schema = Schema { sqlite: "", mysql: "" };
    let target = Db::open(to, &NOTHING, service)?;
    let mut writing = target.lock();
    writing.transaction(|writing| {
        for table in tables {
            writing.execute(&format!("DELETE FROM \"{table}\""), &[])?;
        }
        Ok(())
    })
}

/// Drops every table of the store at `location`, its mark included: what is left
/// of a community that is gone for good (a host's purge). A store sharing a
/// database loses only its own tables; one with a database of its own is left an
/// empty database (dropping that is the database's admin's).
pub fn drop_store(location: &Location, service: &str) -> Result<usize> {
    const NOTHING: Schema = Schema { sqlite: "", mysql: "" };
    let store = Db::open(location, &NOTHING, service)?;
    let mut writing = store.lock();
    let tables = writing.tables()?;
    for table in &tables {
        writing.execute(&format!("DROP TABLE IF EXISTS \"{table}\""), &[])?;
    }
    for table in UPKEEP_TABLES {
        writing.execute(&format!("DROP TABLE IF EXISTS \"{table}\""), &[])?;
    }
    Ok(tables.len())
}

fn copy_tables(from: &Location, to: &Location, service: &str, skip: &[&str], only_held: bool) -> Result<Copied> {
    const NOTHING: Schema = Schema { sqlite: "", mysql: "" };
    let (source, target) = (Db::open(from, &NOTHING, service)?, Db::open(to, &NOTHING, service)?);
    let mut reading = source.lock();
    let mut writing = target.lock();
    let mut tables: Vec<String> = reading.tables()?.into_iter().filter(|table| !skip.contains(&table.as_str())).collect();
    if only_held {
        let held = writing.tables()?;
        tables.retain(|table| held.contains(table));
    }
    writing.transaction(|writing| {
        let mut copied = Vec::new();
        for table in &tables {
            let quoted = format!("\"{table}\"");
            let held: i64 = writing.query_value(&format!("SELECT COUNT(*) FROM {quoted}"), &[])?;
            if held > 0 {
                return Err(Error::Other(format!("{table} at {to} isn't empty: a store is copied only into one that has nothing")));
            }
            let (columns, rows) = reading.dump(table)?;
            if !columns.is_empty() {
                let names = columns.iter().map(|column| format!("\"{column}\"")).collect::<Vec<_>>().join(", ");
                let places = (1..=columns.len()).map(|n| format!("?{n}")).collect::<Vec<_>>().join(", ");
                let insert = format!("INSERT INTO {quoted} ({names}) VALUES ({places})");
                // As they were read: a DID as the store kept it.
                writing.as_they_are(|writing| rows.iter().try_for_each(|row| writing.execute(&insert, row).map(|_| ())))?;
            }
            copied.push((table.clone(), rows.len()));
        }
        // The long forms of the DIDs the rows keep short, as they are: added to
        // whatever is there (each is one DID's whichever store has it).
        let (_, long_forms) = reading.dump("wyvrn_long_forms")?;
        writing.as_they_are(|writing| {
            for row in &long_forms {
                writing.execute("INSERT OR IGNORE INTO wyvrn_long_forms (short_form, long_form) VALUES (?1, ?2)", row)?;
            }
            Ok::<_, Error>(())
        })?;
        Ok(copied)
    })
}

/// Said on every new MySQL connection. `||` joins text and "…" quotes a name, as
/// in SQLite; and a value that doesn't fit its column is refused, not cut short.
const SESSION: [&str; 2] = ["SET SESSION sql_mode = 'STRICT_ALL_TABLES,PIPES_AS_CONCAT,ANSI_QUOTES,NO_ENGINE_SUBSTITUTION'", "SET NAMES utf8mb4 COLLATE utf8mb4_bin"];

/// `sql` with every table it names called as `naming` says: `posts` becomes
/// `"c12_posts"`, or `"db"."c12_posts"` where the database is said too. A table
/// is the name after `FROM`, `INTO`, `JOIN`, `UPDATE` and `TABLE` (past `OR
/// IGNORE` and `IF NOT EXISTS`), and after `ON` in `CREATE INDEX`, whose own name
/// is given the prefix (an index's name is the database's in SQLite). A table a
/// statement qualifies its columns with (`reactions.emoji`) and gives no other
/// name keeps its own as one (`"c12_reactions" AS reactions`). Strings and `--`
/// comments are left as they are. Keywords are recognised in capitals only, as
/// every statement here is written.
fn renamed(sql: &str, naming: &Naming) -> String {
    /// Whether `sql` names a column `table.column`.
    fn qualifies(sql: &str, table: &str) -> bool {
        let wanted = format!("{table}.");
        sql.match_indices(&wanted).any(|(at, _)| !sql[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '"'))
    }
    /// Whether what follows a table gives it a name of its own.
    fn aliased(rest: &str) -> bool {
        const NOT_A_NAME: &[&str] = &[
            "WHERE", "ORDER", "GROUP", "LIMIT", "OFFSET", "LEFT", "RIGHT", "INNER", "CROSS", "OUTER", "NATURAL", "JOIN", "ON", "USING", "UNION", "EXCEPT",
            "INTERSECT", "HAVING", "WINDOW", "SET", "VALUES", "SELECT", "DEFAULT",
        ];
        let rest = rest.trim_start();
        let word: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        !word.is_empty() && !NOT_A_NAME.contains(&word.as_str())
    }
    #[derive(PartialEq)]
    enum Next {
        Nothing,
        Table,
        IndexName,
        IndexOn,
    }
    let table = |name: &str| match &naming.database {
        Some(database) => format!("\"{database}\".\"{}{name}\"", naming.prefix),
        None => format!("\"{}{name}\"", naming.prefix),
    };
    let mut said = String::with_capacity(sql.len() + 64);
    let mut next = Next::Nothing;
    let bytes = sql.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let c = bytes[at];
        if c == b'\'' {
            let end = sql[at + 1..].find('\'').map_or(sql.len(), |i| at + 1 + i + 1);
            said.push_str(&sql[at..end]);
            at = end;
        } else if c == b'-' && bytes.get(at + 1) == Some(&b'-') {
            let end = sql[at..].find('\n').map_or(sql.len(), |i| at + i);
            said.push_str(&sql[at..end]);
            at = end;
        } else if c == b'"' || c.is_ascii_alphanumeric() || c == b'_' {
            let (end, name) = if c == b'"' {
                let end = sql[at + 1..].find('"').map_or(sql.len(), |i| at + 1 + i + 1);
                (end, sql[at + 1..end.saturating_sub(1).max(at + 1)].to_string())
            } else {
                let end = sql[at..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).map_or(sql.len(), |i| at + i);
                (end, sql[at..end].to_string())
            };
            let word = &sql[at..end];
            match (c == b'"', word) {
                (false, "FROM" | "INTO" | "JOIN" | "UPDATE" | "TABLE") => {
                    said.push_str(word);
                    next = Next::Table;
                }
                (false, "INDEX") => {
                    said.push_str(word);
                    next = Next::IndexName;
                }
                (false, "ON") if next == Next::IndexOn => {
                    said.push_str(word);
                    next = Next::Table;
                }
                (false, "OR" | "IGNORE" | "IF" | "NOT" | "EXISTS") if matches!(next, Next::Table | Next::IndexName) => said.push_str(word),
                _ if next == Next::Table => {
                    said.push_str(&table(&name));
                    if qualifies(sql, &name) && !aliased(&sql[end..]) {
                        said.push_str(" AS ");
                        said.push_str(&name);
                    }
                    next = Next::Nothing;
                }
                _ if next == Next::IndexName => {
                    said.push_str(&format!("\"{}{name}\"", naming.prefix));
                    next = Next::IndexOn;
                }
                _ => said.push_str(word),
            }
            at = end;
        } else {
            if !c.is_ascii_whitespace() && next == Next::Table || c == b'(' && next == Next::IndexName || c == b';' {
                // A subquery, `INDEX (…)` in a MySQL table, or the statement's end.
                next = Next::Nothing;
            }
            let end = at + sql[at..].chars().next().map_or(1, char::len_utf8);
            said.push_str(&sql[at..end]);
            at = end;
        }
    }
    said
}

fn scratch_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{}_{}_{}", std::process::id(), nanos, NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Prepared statements kept per MySQL connection ([`mysql_options`]).
const STATEMENT_CACHE: usize = 128;

fn mysql_options(url: &str) -> Result<mysql::Opts> {
    let options = mysql::Opts::from_url(url).map_err(|err| Error::Other(format!("the database URL can't be read: {err}")))?;
    // An UPDATE says how many rows it found, not how many it changed: as SQLite's
    // does, and as the stores read it ("was there one?").
    //
    // A statement not among a connection's prepared ones is prepared first: a round
    // trip more, 23 ms from the production host (2026-11-26). The driver keeps 32,
    // and a host's communities each name their own tables, so the same statement is
    // a different one in each: 128, unless WYVRN_MYSQL_STATEMENT_CACHE says. The
    // server holds at most `max_prepared_stmt_count` (16,382 by default) across
    // every connection: 32 connections at 128 is 4,096.
    let cached = std::env::var("WYVRN_MYSQL_STATEMENT_CACHE").ok().and_then(|n| n.parse().ok()).unwrap_or(STATEMENT_CACHE);
    Ok(mysql::OptsBuilder::from_opts(options).additional_capabilities(mysql::consts::CapabilityFlags::CLIENT_FOUND_ROWS).stmt_cache_size(cached).into())
}

fn mysql_connection(options: &mysql::Opts) -> Result<mysql::Conn> {
    let mut connection = mysql::Conn::new(options.clone())?;
    for statement in SESSION {
        connection.query_drop(statement)?;
    }
    Ok(connection)
}

/// A statement as MySQL takes it, and which parameter goes in each of its places.
///
/// The parameters lose their numbers (`?2` used twice is two places given the same
/// value), and SQLite's "or" clauses become MySQL's words for the same things.
fn for_mysql(sql: &str) -> (String, Vec<usize>) {
    let sql = sql.replace("INSERT OR IGNORE", "INSERT IGNORE").replace("INSERT OR REPLACE", "REPLACE").replace("UPDATE OR IGNORE", "UPDATE IGNORE");
    let mut said = String::with_capacity(sql.len());
    let mut places = Vec::new();
    let mut characters = sql.chars().peekable();
    let mut quoted: Option<char> = None;
    while let Some(character) = characters.next() {
        said.push(character);
        match quoted {
            Some(quote) if character == quote => quoted = None,
            Some(_) => {}
            None if character == '\'' || character == '"' => quoted = Some(character),
            None if character == '?' => {
                let mut number = String::new();
                while let Some(digit) = characters.peek().filter(|c| c.is_ascii_digit()) {
                    number.push(*digit);
                    characters.next();
                }
                places.push(number.parse::<usize>().map_or(places.len(), |n| n.saturating_sub(1)));
            }
            None => {}
        }
    }
    (said, places)
}

impl rusqlite::ToSql for Value {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput, ValueRef};
        Ok(ToSqlOutput::Borrowed(match self {
            Value::Null => ValueRef::Null,
            Value::Int(number) => ValueRef::Integer(*number),
            Value::Text(text) => ValueRef::Text(text.as_bytes()),
            Value::Blob(bytes) => ValueRef::Blob(bytes),
        }))
    }
}

fn from_sqlite(row: &rusqlite::Row<'_>, columns: usize) -> rusqlite::Result<Row> {
    use rusqlite::types::ValueRef;
    (0..columns)
        .map(|index| {
            Ok(match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(number) => Value::Int(number),
                ValueRef::Real(number) => Value::Int(number as i64),
                ValueRef::Text(text) => Value::Text(String::from_utf8_lossy(text).into_owned()),
                ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
            })
        })
        .collect::<rusqlite::Result<Vec<_>>>()
        .map(Row)
}

fn from_mysql(row: mysql::Row) -> Row {
    Row(row
        .unwrap()
        .into_iter()
        .map(|value| match value {
            mysql::Value::NULL => Value::Null,
            mysql::Value::Int(number) => Value::Int(number),
            mysql::Value::UInt(number) => Value::Int(number as i64),
            mysql::Value::Float(number) => Value::Int(number as i64),
            mysql::Value::Double(number) => Value::Int(number as i64),
            // Text and bytes arrive alike; what reads the column says which it wants.
            mysql::Value::Bytes(bytes) => Value::Blob(bytes),
            other => Value::Text(other.as_sql(true)),
        })
        .collect())
}

fn to_mysql(sql: &str, params: &[Value]) -> Result<(String, mysql::Params)> {
    let (said, places) = for_mysql(sql);
    if places.is_empty() {
        return Ok((said, mysql::Params::Empty));
    }
    let values = places
        .iter()
        .map(|&place| {
            Ok(match params.get(place).ok_or_else(|| Error::Other(format!("a statement wants parameter {} and was given {}", place + 1, params.len())))? {
                Value::Null => mysql::Value::NULL,
                Value::Int(number) => mysql::Value::Int(*number),
                Value::Text(text) => mysql::Value::Bytes(text.clone().into_bytes()),
                Value::Blob(bytes) => mysql::Value::Bytes(bytes.clone()),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((said, mysql::Params::Positional(values)))
}

/// Runs something that waits on the network without holding up the rest of the
/// service, where there is a rest of it to hold up.
fn waiting<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// What a statement did, and what it answered with.
#[derive(Clone)]
struct Outcome {
    affected: usize,
    inserted: i64,
    rows: Vec<Row>,
}

/// Says a statement on a MySQL connection.
/// Which columns of a table hold at most how many characters, and which are keys:
/// read from `information_schema` the first time a table is written, kept.
type TableShape = HashMap<String, (Option<u64>, bool)>;

fn shape_of(connection: &mut impl Queryable, table: &Named) -> Option<TableShape> {
    static SHAPES: std::sync::LazyLock<Mutex<HashMap<String, TableShape>>> = std::sync::LazyLock::new(Default::default);
    let key = format!("{}.{}", table.database.as_deref().unwrap_or(""), table.table);
    if let Some(shape) = SHAPES.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return Some(shape.clone());
    }
    let rows: Vec<(String, Option<u64>, String)> = connection
        .exec(
            "SELECT COLUMN_NAME, CHARACTER_MAXIMUM_LENGTH, COLUMN_KEY FROM information_schema.columns WHERE table_schema = COALESCE(?, DATABASE()) AND table_name = ?",
            (table.database.clone(), table.table.clone()),
        )
        .ok()?;
    if rows.is_empty() {
        return None;
    }
    let shape: TableShape = rows.into_iter().map(|(column, most, key)| (column.to_ascii_lowercase(), (most, key == "PRI" || key == "UNI"))).collect();
    SHAPES.lock().unwrap_or_else(|p| p.into_inner()).insert(key, shape.clone());
    Some(shape)
}

/// A table as a statement names it: `t`, `"t"`, or `"db"."t"` (a shared server's,
/// as [`renamed`] writes it).
#[derive(Debug, PartialEq)]
struct Named {
    database: Option<String>,
    table: String,
}

fn named(text: &str) -> Named {
    let unquote = |part: &str| part.trim().trim_matches('"').trim_matches('`').to_string();
    match text.trim().split_once("\".\"").or_else(|| text.trim().split_once("`.`")) {
        Some((database, table)) => Named { database: Some(unquote(database)), table: unquote(table) },
        None => Named { database: None, table: unquote(text) },
    }
}

/// The table, columns and parameter places of `UPDATE t SET a = ?1, b = ?2 ...`,
/// where every assignment is that simple; a column set otherwise has no place.
fn update_shape(sql: &str) -> Option<(Named, Vec<(String, Option<usize>)>)> {
    let trimmed = sql.trim_start();
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("UPDATE ") {
        return None;
    }
    let set = upper.find(" SET ")?;
    // `UPDATE OR IGNORE t` (SQLite's, `UPDATE IGNORE` on MySQL) names `t`: read as
    // `OR IGNORE t`, the check was skipped (WYV-60).
    let mut from = 7;
    for modifier in ["OR IGNORE ", "OR REPLACE ", "OR ABORT ", "OR FAIL ", "OR ROLLBACK ", "LOW_PRIORITY ", "IGNORE "] {
        if upper[from..].starts_with(modifier) {
            from += modifier.len();
        }
    }
    let table = named(&trimmed[from..set]);
    let end = upper[set..].find(" WHERE ").map_or(trimmed.len(), |at| set + at);
    let assignments = trimmed[set + 5..end]
        .split(',')
        .filter_map(|assignment| {
            let (column, value) = assignment.split_once('=')?;
            let place = value.trim().strip_prefix('?').and_then(|n| n.parse::<usize>().ok()).map(|n| n - 1);
            Some((column.trim().trim_matches('"').trim_matches('`').to_ascii_lowercase(), place))
        })
        .collect();
    Some((table, assignments))
}

/// The table, columns and parameter places of `INSERT [OR ...] INTO t (a, b) VALUES (?1, ?2)`,
/// where it is that; a column given a literal has no place.
fn insert_shape(sql: &str) -> Option<(Named, Vec<(String, Option<usize>)>)> {
    let upper = sql.trim_start().to_ascii_uppercase();
    if !(upper.starts_with("INSERT") || upper.starts_with("REPLACE")) {
        return None;
    }
    let into = upper.find(" INTO ")? + 6;
    let rest = &sql.trim_start()[into..];
    let open = rest.find('(')?;
    let table = named(&rest[..open]);
    let close = rest.find(')')?;
    let columns: Vec<String> = rest[open + 1..close].split(',').map(|c| c.trim().trim_matches('"').trim_matches('`').to_ascii_lowercase()).collect();
    let after = &rest[close + 1..];
    let values_at = after.to_ascii_uppercase().find("VALUES")?;
    let tuple = &after[values_at + 6..];
    let (start, end) = (tuple.find('(')?, tuple.find(')')?);
    let places: Vec<Option<usize>> = tuple[start + 1..end].split(',').map(|v| v.trim().strip_prefix('?').and_then(|n| n.parse::<usize>().ok()).map(|n| n - 1)).collect();
    (places.len() == columns.len()).then(|| (table, columns.into_iter().zip(places).collect()))
}

/// What MySQL would take differently from SQLite (security review WYV-60): an
/// `INSERT IGNORE` cuts a value too long for its column to fit, where SQLite keeps
/// it whole; and its `_bin` collations pad, so `'x'` and `'x '` are one key there
/// and two in SQLite. Refused here instead: a value longer than its column, and a
/// key with spaces round it. Inserts and simple updates, on a database of its own
/// or a shared server's (`"db"."prefix_t"`).
fn check_written(connection: &mut impl Queryable, sql: &str, params: &[Value]) -> Result<()> {
    let Some((named, columns)) = insert_shape(sql).or_else(|| update_shape(sql)) else { return Ok(()) };
    let Some(shape) = shape_of(connection, &named) else { return Ok(()) };
    let table = &named.table;
    for (column, place) in columns {
        let (Some(place), Some((most, key))) = (place, shape.get(&column)) else { continue };
        let (length, padded) = match params.get(place) {
            Some(Value::Text(text)) => (text.chars().count() as u64, text.trim() != text),
            Some(Value::Blob(bytes)) => (bytes.len() as u64, false),
            _ => continue,
        };
        if most.is_some_and(|most| length > most) {
            return Err(Error::Other(format!("{table}.{column} holds at most {} characters; it was given {length}", most.unwrap_or(0))));
        }
        if *key && padded {
            return Err(Error::Other(format!("{table}.{column} is a key, and a key has no spaces round it")));
        }
    }
    Ok(())
}

fn say_on(connection: &mut impl Queryable, sql: &str, params: &[Value]) -> Result<Outcome> {
    check_written(connection, sql, params)?;
    let (said, values) = to_mysql(sql, params)?;
    let mut answer = connection.exec_iter(said, values)?;
    let affected = answer.affected_rows() as usize;
    let inserted = answer.last_insert_id().unwrap_or(0) as i64;
    let mut rows = Vec::new();
    for row in answer.by_ref() {
        rows.push(from_mysql(row?));
    }
    Ok(Outcome { affected, inserted, rows })
}

/// Reading a whole table off a MySQL connection, pooled or not.
trait MySqlReading {
    fn dump(&mut self, sql: &str) -> Result<(Vec<String>, Vec<Vec<Value>>)>;
}

impl<T: Queryable> MySqlReading for T {
    fn dump(&mut self, sql: &str) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        // The binary protocol: numbers come as numbers, not written out.
        let mut answer = self.exec_iter(sql, ())?;
        let columns = answer.columns();
        let names: Vec<String> = columns.as_ref().iter().map(|column| column.name_str().into_owned()).collect();
        // Text and bytes arrive alike; a column whose character set is binary's (63)
        // holds bytes, any other text.
        let text: Vec<bool> = columns.as_ref().iter().map(|column| column.character_set() != 63).collect();
        let mut rows = Vec::new();
        for row in answer.by_ref() {
            let Row(values) = from_mysql(row?);
            rows.push(
                values
                    .into_iter()
                    .zip(&text)
                    .map(|(value, &text)| match value {
                        Value::Blob(bytes) if text => String::from_utf8(bytes).map_or_else(|bytes| Value::Blob(bytes.into_bytes()), Value::Text),
                        other => other,
                    })
                    .collect(),
            );
        }
        Ok((names, rows))
    }
}

/// Whether a MySQL error says the connection has gone, so that the statement can
/// be said again on another.
fn gone(error: &Error) -> bool {
    matches!(error, Error::MySql(mysql::Error::IoError(_) | mysql::Error::CodecError(_)))
}

impl MySql {
    /// The connection, known to be there: one left a while is asked, and made
    /// again if it has gone (a server restarted, an idle connection closed).
    fn ready(&mut self, in_transaction: bool) -> Result<()> {
        if !in_transaction && self.used.elapsed() > CHECK_AFTER && self.connection.ping().is_err() {
            self.connection = mysql_connection(&self.options)?;
        }
        self.used = Instant::now();
        Ok(())
    }

    fn say(&mut self, sql: &str, params: &[Value]) -> Result<Outcome> {
        say_on(&mut self.connection, sql, params)
    }
}

/// How many times a statement is said on another shared connection when the one
/// it was said on has gone: after a server restarts, every one kept has.
const TRIES: usize = 4;

impl Session<'_> {
    /// Says `work` on the shared connection this session holds, taking one first. A
    /// connection that has gone is let go of (not given back) and, outside a
    /// transaction, the work is done again on another.
    fn on_shared<T>(&mut self, work: impl Fn(&mut mysql::PooledConn) -> Result<T>) -> Result<T> {
        let Backend::Pooled(pool) = &*self.backend else { unreachable!("on_shared without a pool") };
        let pool = pool.clone();
        let in_transaction = self.in_transaction;
        waiting(|| {
            let mut tries = 0;
            loop {
                if self.pooled.is_none() {
                    let pinned = self.group.and_then(|group| group.lock().unwrap_or_else(|p| p.into_inner()).as_mut().and_then(|group| group.pinned.take()));
                    self.pooled = Some(match pinned {
                        Some(connection) => connection,
                        None => pool.get_conn()?,
                    });
                }
                let connection = self.pooled.as_mut().expect("just taken");
                match work(connection) {
                    Err(error) if gone(&error) => {
                        drop(self.pooled.take().map(mysql::PooledConn::unwrap));
                        tries += 1;
                        if in_transaction || tries >= TRIES {
                            return Err(error);
                        }
                    }
                    done => return done,
                }
            }
        })
    }

    /// Says `sql`, a long-form `did:peer:4` among `params` said by its short form,
    /// and what it answers with any short form this store has the long form of
    /// given back long ([`long_forms`]).
    fn say(&mut self, sql: &str, params: &[Value]) -> Result<Outcome> {
        if self.raw {
            return self.say_kept(sql, params);
        }
        let shortened = self.shortened(params)?;
        let params = shortened.as_deref().unwrap_or(params);
        #[cfg(debug_assertions)]
        if let Some(text) = params.iter().find_map(|param| match param {
            Value::Text(text) if text.starts_with("did:peer:4") && text.len() > 3000 => Some(text),
            _ => None,
        }) {
            // What MySQL's DID columns would refuse, refused in tests on SQLite too.
            return Err(Error::Other(format!("a did:peer:4 of {} characters that can't be kept short: {}…", text.len(), &text[..80])));
        }
        let mut outcome = self.say_kept(sql, params)?;
        self.lengthened(&mut outcome.rows)?;
        Ok(outcome)
    }

    /// `params` with each long-form `did:peer:4` in its short form, and the long
    /// form written down; `None` where there was none.
    fn shortened(&mut self, params: &[Value]) -> Result<Option<Vec<Value>>> {
        let mut shortened: Option<Vec<Value>> = None;
        for (at, param) in params.iter().enumerate() {
            let Value::Text(text) = param else { continue };
            let Some((short, long)) = long_forms::shortened(text) else { continue };
            let short_did = &short[..long_forms::SHORT_LENGTH];
            long_forms::hold(short_did, long);
            if !self.long_forms.is_written(short_did) {
                self.say_kept("INSERT OR IGNORE INTO wyvrn_long_forms (short_form, long_form) VALUES (?1, ?2)", &[Value::Text(short_did.to_string()), Value::Text(long.to_string())])?;
                self.long_forms.written(short_did);
                self.long_forms.forget_unknown(short_did);
            }
            shortened.get_or_insert_with(|| params.to_vec())[at] = Value::Text(short);
        }
        Ok(shortened)
    }

    /// `rows` with each short-form `did:peer:4` whose long form this store has
    /// given back as that.
    fn lengthened(&mut self, rows: &mut [Row]) -> Result<()> {
        fn bytes(value: &Value) -> Option<&[u8]> {
            match value {
                Value::Text(text) => Some(text.as_bytes()),
                Value::Blob(bytes) => Some(bytes),
                _ => None,
            }
        }
        let mut shorts: Vec<String> = Vec::new();
        for value in rows.iter().flat_map(|row| row.0.iter()) {
            if let Some((short, _)) = bytes(value).and_then(long_forms::short_form) {
                if !shorts.iter().any(|seen| seen == short) {
                    shorts.push(short.to_string());
                }
            }
        }
        if shorts.is_empty() {
            return Ok(());
        }
        let asked: Vec<String> = shorts.into_iter().filter(|short| long_forms::held_long_form(short).is_none() && !self.long_forms.is_unknown(short)).collect();
        for some in asked.chunks(200) {
            let places = (1..=some.len()).map(|n| format!("?{n}")).collect::<Vec<_>>().join(", ");
            let params: Vec<Value> = some.iter().map(|short| Value::Text(short.clone())).collect();
            let found = self.say_kept(&format!("SELECT short_form, long_form FROM wyvrn_long_forms WHERE short_form IN ({places})"), &params)?;
            for row in &found.rows {
                long_forms::hold(&row.get::<String>(0)?, &row.get::<String>(1)?);
            }
            for short in some.iter().filter(|short| long_forms::held_long_form(short).is_none()) {
                self.long_forms.unknown(short);
            }
        }
        for value in rows.iter_mut().flat_map(|row| row.0.iter_mut()) {
            let Some((short, rest)) = bytes(value).and_then(long_forms::short_form) else { continue };
            let Some(long) = long_forms::held_long_form(short).map(|long| format!("{long}{rest}")) else { continue };
            *value = match value {
                Value::Blob(_) => Value::Blob(long.into_bytes()),
                _ => Value::Text(long),
            };
        }
        Ok(())
    }

    /// Does `work` with what it says said as it is and what it reads read as it is:
    /// no `did:peer:4` made short or long ([`long_forms`]). For bringing together
    /// what a store kept under both forms of one DID ([`Db::long_forms_left`]).
    pub fn as_they_are<T, E>(&mut self, work: impl FnOnce(&mut Self) -> std::result::Result<T, E>) -> std::result::Result<T, E> {
        let raw = std::mem::replace(&mut self.raw, true);
        let done = work(self);
        self.raw = raw;
        done
    }

    /// Once for each store: every long-form `did:peer:4` in its rows, in any column
    /// that holds text, made its short form, and the long form written down. A row
    /// that can't be (its short form's is there already) is left, and said in
    /// [`Db::long_forms_left`].
    fn keep_long_forms_short(&mut self, only: Option<&[String]>) -> Result<()> {
        // In one transaction: written to disk once, and all done or none (tried
        // again the next time the store is opened).
        self.as_they_are(|session| session.transaction(|session| {
            if session.query_row("SELECT 1 FROM wyvrn_migrated WHERE name = ?1", &[Value::Text(SHORTENED.into())], |_| Ok(()))?.is_some() {
                return Ok(());
            }
            let mut left: Vec<(String, String)> = Vec::new();
            let mut changed = 0usize;
            for table in session.tables()?.into_iter().filter(|table| only.is_none_or(|only| only.contains(table))) {
                for column in session.text_columns(&table)? {
                    let found: Vec<String> = session.query(&format!("SELECT DISTINCT \"{column}\" FROM \"{table}\" WHERE \"{column}\" LIKE 'did:peer:4zQm%:%'"), &[], |row| row.get(0))?;
                    for value in found {
                        let Some((short, long)) = long_forms::shortened(&value) else { continue };
                        let short_did = &short[..long_forms::SHORT_LENGTH];
                        session.execute("INSERT OR IGNORE INTO wyvrn_long_forms (short_form, long_form) VALUES (?1, ?2)", &[Value::Text(short_did.to_string()), Value::Text(long.to_string())])?;
                        changed += session.execute(&format!("UPDATE OR IGNORE \"{table}\" SET \"{column}\" = ?1 WHERE \"{column}\" = ?2"), &[Value::Text(short.clone()), Value::Text(value.clone())])?;
                        let still: i64 = session.query_value(&format!("SELECT COUNT(*) FROM \"{table}\" WHERE \"{column}\" = ?1"), &[Value::Text(value.clone())])?;
                        if still > 0 {
                            tracing::warn!(%table, %column, did = %short, "a long-form did:peer:4 left as it was: its short form is there already");
                            if !left.iter().any(|(l, _)| l == long) {
                                left.push((long.to_string(), short_did.to_string()));
                            }
                        }
                    }
                }
            }
            session.execute("INSERT OR IGNORE INTO wyvrn_migrated (name) VALUES (?1)", &[Value::Text(SHORTENED.into())])?;
            if changed > 0 {
                tracing::info!(changed, "long-form did:peer:4s kept by their short form from now on");
            }
            *session.long_forms.left.lock().unwrap_or_else(|p| p.into_inner()) = left;
            Ok(())
        }))
    }

    /// The columns of `table` that can hold text.
    fn text_columns(&mut self, table: &str) -> Result<Vec<String>> {
        let naming = self.naming.cloned();
        let real = format!("{}{table}", naming.as_ref().map(|naming| naming.prefix.as_str()).unwrap_or_default());
        let columns: Vec<(String, String)> = match &*self.backend {
            Backend::Sqlite(_) => self.as_written("SELECT name, type FROM pragma_table_info(?1)", &[Value::Text(real)])?,
            _ => {
                let database = naming.and_then(|naming| naming.database).map_or(Value::Null, Value::Text);
                self.as_written("SELECT column_name, data_type FROM information_schema.columns WHERE table_schema = COALESCE(?1, DATABASE()) AND table_name = ?2", &[database, Value::Text(real)])?
            }
        }
        .rows
        .iter()
        .map(|row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)))
        .collect::<Result<_>>()?;
        Ok(columns
            .into_iter()
            .filter(|(_, kind)| {
                let kind = kind.to_ascii_uppercase();
                kind.is_empty() || kind.contains("TEXT") || kind.contains("CHAR") || kind.contains("CLOB")
            })
            .map(|(name, _)| name)
            .collect())
    }

    fn say_kept(&mut self, sql: &str, params: &[Value]) -> Result<Outcome> {
        let Some(cache) = self.cache else { return self.say_to_database(sql, params) };
        if let Some(table) = table_written(sql) {
            let said = self.say_to_database(sql, params);
            // A write that changed no row (a DELETE of what isn't there, an INSERT
            // OR IGNORE of what is) leaves what was read as it was: kept. A
            // community's look every 30 seconds at whether to tell its members
            // anything (a DELETE from `settings`) let go of everything read from it.
            if !matches!(&said, Ok(outcome) if outcome.affected == 0 && !table.is_empty()) {
                cache.written(&table);
            }
            return said;
        }
        if self.in_transaction {
            return self.say_to_database(sql, params);
        }
        let Some((key, tables)) = cache.key(sql, params) else { return self.say_to_database(sql, params) };
        if let Some(outcome) = cache.get(&key) {
            return Ok(outcome);
        }
        let outcome = self.say_to_database(sql, params)?;
        cache.keep(key, tables, &outcome);
        Ok(outcome)
    }

    fn say_to_database(&mut self, sql: &str, params: &[Value]) -> Result<Outcome> {
        STATEMENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if TALLYING.load(std::sync::atomic::Ordering::Relaxed) {
            *TALLY.lock().unwrap_or_else(|p| p.into_inner()).entry(sql.to_string()).or_default() += 1;
        }
        let renamed_sql;
        let sql = match self.naming {
            Some(naming) => {
                renamed_sql = renamed(sql, naming);
                renamed_sql.as_str()
            }
            None => sql,
        };
        if matches!(&*self.backend, Backend::Pooled(_)) {
            return self.on_shared(|connection| say_on(connection, sql, params));
        }
        let in_transaction = self.in_transaction;
        match &mut *self.backend {
            Backend::Sqlite(connection) => {
                let mut statement = connection.prepare_cached(sql)?;
                let columns = statement.column_count();
                if columns == 0 {
                    let affected = statement.execute(rusqlite::params_from_iter(params))?;
                    drop(statement);
                    return Ok(Outcome { affected, inserted: connection.last_insert_rowid(), rows: Vec::new() });
                }
                let rows = statement.query_map(rusqlite::params_from_iter(params), |row| from_sqlite(row, columns))?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(Outcome { affected: 0, inserted: 0, rows })
            }
            Backend::MySql(mysql) => waiting(|| {
                mysql.ready(in_transaction)?;
                match mysql.say(sql, params) {
                    // The connection went (the server restarted, or closed it): said
                    // again on a new one. Not part-way through a transaction, whose
                    // earlier statements went with it.
                    Err(error) if gone(&error) && !in_transaction => {
                        mysql.connection = mysql_connection(&mysql.options)?;
                        mysql.say(sql, params)
                    }
                    answer => answer,
                }
            }),
            Backend::Pooled(_) => unreachable!("said above"),
        }
    }

    /// The store's own tables, by the names its statements give them: for a store
    /// in a database of its own, every table there; for one sharing a database, those
    /// whose names start with its prefix, without it (no store's prefix starts
    /// another's: see [`Location::Shared`]). The services' mark is left out.
    pub fn tables(&mut self) -> Result<Vec<String>> {
        let naming = self.naming.cloned();
        let listed: Vec<String> = match (&*self.backend, &naming) {
            (Backend::Sqlite(_), _) => self.as_written("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name", &[])?,
            (_, Some(Naming { database: Some(database), .. })) => {
                self.as_written("SELECT table_name FROM information_schema.tables WHERE table_schema = ?1 ORDER BY table_name", &[Value::Text(database.clone())])?
            }
            _ => self.as_written("SELECT table_name FROM information_schema.tables WHERE table_schema = DATABASE() ORDER BY table_name", &[])?,
        }
        .rows
        .iter()
        .map(|row| row.get::<String>(0))
        .collect::<Result<_>>()?;
        let prefix = naming.map(|naming| naming.prefix).unwrap_or_default();
        Ok(listed.into_iter().filter_map(|name| name.strip_prefix(prefix.as_str()).map(str::to_string)).filter(|name| !UPKEEP_TABLES.contains(&name.as_str())).collect())
    }

    /// How much the store takes up, in bytes: SQLite's pages; MySQL's tables (those
    /// of this store alone, where it shares a database), data and indexes, as
    /// `information_schema` last counted them (an estimate, refreshed as MySQL
    /// does).
    pub fn bytes_used(&mut self) -> Result<u64> {
        let naming = self.naming.cloned();
        let size: i64 = match (&*self.backend, &naming) {
            (Backend::Sqlite(_), _) => self.as_written("SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()", &[])?.rows.first().map(|row| row.get::<i64>(0)).transpose()?.unwrap_or(0),
            (_, Some(Naming { database, prefix })) => {
                let schema = database.clone().map(Value::Text).unwrap_or(Value::Null);
                let like = Value::Text(format!("{}%", prefix.replace('_', "\\_")));
                self.as_written(
                    "SELECT CAST(COALESCE(SUM(data_length + index_length), 0) AS SIGNED) FROM information_schema.tables WHERE table_schema = COALESCE(?1, DATABASE()) AND table_name LIKE ?2",
                    &[schema, like],
                )?
                .rows
                .first()
                .map(|row| row.get::<i64>(0))
                .transpose()?
                .unwrap_or(0)
            }
            _ => self
                .as_written("SELECT CAST(COALESCE(SUM(data_length + index_length), 0) AS SIGNED) FROM information_schema.tables WHERE table_schema = DATABASE()", &[])?
                .rows
                .first()
                .map(|row| row.get::<i64>(0))
                .transpose()?
                .unwrap_or(0),
        };
        Ok(size.max(0) as u64)
    }

    /// Every row of `table`, with its columns' names: text as text and bytes as
    /// bytes, as each column holds them.
    pub fn dump(&mut self, table: &str) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        let sql = match self.naming {
            Some(naming) => renamed(&format!("SELECT * FROM \"{table}\""), naming),
            None => format!("SELECT * FROM \"{table}\""),
        };
        let read = |connection: &mut dyn MySqlReading| connection.dump(&sql);
        match &mut *self.backend {
            Backend::Sqlite(connection) => {
                let mut statement = connection.prepare(&sql)?;
                let columns: Vec<String> = statement.column_names().into_iter().map(str::to_string).collect();
                let count = columns.len();
                let rows = statement.query_map([], |row| from_sqlite(row, count))?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((columns, rows.into_iter().map(|row| row.0).collect()))
            }
            Backend::MySql(mysql) => waiting(|| read(&mut mysql.connection)),
            Backend::Pooled(_) => self.on_shared(|connection| read(connection)),
        }
    }

    /// At most `limit` rows of `table` from the `offset`th on, as [`Session::dump`]
    /// reads them, in the order they were written: the same rows each time it is
    /// asked of a store nothing writes to (community-move/1.0 cuts its pieces so,
    /// from a snapshot). SQLite only: its rows have an order of their own (`rowid`),
    /// and MySQL's don't.
    pub fn dump_page(&mut self, table: &str, offset: usize, limit: usize) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        let sql = match self.naming {
            Some(naming) => renamed(&format!("SELECT * FROM \"{table}\" ORDER BY rowid LIMIT {limit} OFFSET {offset}"), naming),
            None => format!("SELECT * FROM \"{table}\" ORDER BY rowid LIMIT {limit} OFFSET {offset}"),
        };
        match &mut *self.backend {
            Backend::Sqlite(connection) => {
                let mut statement = connection.prepare(&sql)?;
                let columns: Vec<String> = statement.column_names().into_iter().map(str::to_string).collect();
                let count = columns.len();
                let rows = statement.query_map([], |row| from_sqlite(row, count))?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((columns, rows.into_iter().map(|row| row.0).collect()))
            }
            _ => Err(Error::Other("a table is read a page at a time only from SQLite".into())),
        }
    }

    /// Says a statement as it is written, its table names untouched.
    fn as_written(&mut self, sql: &str, params: &[Value]) -> Result<Outcome> {
        let naming = self.naming.take();
        let said = self.say(sql, params);
        self.naming = naming;
        said
    }

    /// Runs a statement that answers with nothing. Returns how many rows it
    /// touched: for an `UPDATE`, how many it found.
    pub fn execute(&mut self, sql: &str, params: &[Value]) -> Result<usize> {
        Ok(self.say(sql, params)?.affected)
    }

    /// Runs an `INSERT` into a table that numbers its rows, and returns the number
    /// the new row was given.
    pub fn insert(&mut self, sql: &str, params: &[Value]) -> Result<i64> {
        Ok(self.say(sql, params)?.inserted)
    }

    /// Every row a query answers with, each read by `read`.
    pub fn query<T>(&mut self, sql: &str, params: &[Value], read: impl Fn(&Row) -> Result<T>) -> Result<Vec<T>> {
        self.say(sql, params)?.rows.iter().map(read).collect()
    }

    /// The first row a query answers with, if it answers with any.
    pub fn query_row<T>(&mut self, sql: &str, params: &[Value], read: impl Fn(&Row) -> Result<T>) -> Result<Option<T>> {
        self.say(sql, params)?.rows.first().map(read).transpose()
    }

    /// The first column of the one row a query always answers with (a count, a
    /// maximum).
    pub fn query_value<T: FromValue>(&mut self, sql: &str, params: &[Value]) -> Result<T> {
        self.query_row(sql, params, |row| row.get(0))?.ok_or_else(|| Error::Other("a query that always answers answered with nothing".into()))
    }

    /// Does all of `work` or none of it: what it changed is undone if it fails.
    pub fn transaction<T, E: From<Error>>(&mut self, work: impl FnOnce(&mut Self) -> std::result::Result<T, E>) -> std::result::Result<T, E> {
        if let Some(group) = self.group {
            // In a group's transaction: a savepoint in it.
            let name = {
                let mut group = group.lock().unwrap_or_else(|p| p.into_inner());
                let group = group.as_mut().expect("a session in a group has one");
                group.savepoints += 1;
                format!("grouped_{}", group.savepoints)
            };
            self.plainly(&format!("SAVEPOINT {name}"))?;
            return match work(self) {
                Ok(value) => {
                    self.plainly(&format!("RELEASE SAVEPOINT {name}"))?;
                    Ok(value)
                }
                Err(err) => {
                    let _ = self.plainly(&format!("ROLLBACK TO SAVEPOINT {name}"));
                    self.long_forms.forget_written();
                    Err(err)
                }
            };
        }
        self.plainly(match &*self.backend {
            Backend::Sqlite(_) => "BEGIN IMMEDIATE",
            Backend::MySql(_) | Backend::Pooled(_) => "START TRANSACTION",
        })?;
        self.in_transaction = true;
        let done = work(self);
        self.in_transaction = false;
        match done {
            Ok(value) => {
                self.plainly("COMMIT")?;
                Ok(value)
            }
            Err(err) => {
                let _ = self.plainly("ROLLBACK");
                self.long_forms.forget_written();
                Err(err)
            }
        }
    }

    /// Says a statement with no parameters and no answer (its tables named as the
    /// store's are).
    fn plainly(&mut self, sql: &str) -> Result<()> {
        if let Some(cache) = self.cache {
            if !matches!(sql.split_whitespace().next().map(str::to_ascii_uppercase).as_deref(), Some("BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE")) {
                cache.written("");
            }
        }
        let sql = match self.naming {
            Some(naming) => renamed(sql, naming),
            None => sql.to_string(),
        };
        let in_transaction = self.in_transaction;
        match &mut *self.backend {
            Backend::Sqlite(connection) => connection.execute_batch(&sql)?,
            Backend::MySql(mysql) => waiting(|| {
                mysql.ready(in_transaction)?;
                Ok::<_, Error>(mysql.connection.query_drop(&sql)?)
            })?,
            Backend::Pooled(_) => self.on_shared(|connection| Ok(connection.query_drop(&sql)?))?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn on_mysql_a_value_too_long_or_a_key_with_spaces_round_it_is_refused_not_cut() {
        if std::env::var("WYVRN_TEST_DATABASE_URL").map_or(true, |url| url.is_empty()) {
            return;
        }
        const SHAPED: Schema = Schema { sqlite: "CREATE TABLE IF NOT EXISTS shaped (k TEXT PRIMARY KEY, v TEXT)", mysql: "CREATE TABLE IF NOT EXISTS shaped (k VARCHAR(8) PRIMARY KEY, v VARCHAR(4))" };
        let db = Db::scratch(&SHAPED).unwrap();
        let mut writing = db.lock();
        let text = |t: &str| Value::Text(t.to_string());
        // INSERT IGNORE would have cut it to fit (WYV-60).
        assert!(writing.execute("INSERT OR IGNORE INTO shaped (k, v) VALUES (?1, ?2)", &[text("a"), text("too long")]).is_err());
        // 'b' and 'b ' are one key on MySQL, two on SQLite.
        assert!(writing.execute("INSERT INTO shaped (k, v) VALUES (?1, ?2)", &[text("b "), text("x")]).is_err());
        assert_eq!(writing.execute("INSERT OR IGNORE INTO shaped (k, v) VALUES (?1, ?2)", &[text("c"), text("fits")]).unwrap(), 1);
        assert_eq!(writing.execute("INSERT OR IGNORE INTO shaped (k, v) VALUES (?1, ?2)", &[text("c"), text("dup")]).unwrap(), 0);
        // An update is held to the same (WYV-60).
        assert!(writing.execute("UPDATE shaped SET v = ?2 WHERE k = ?1", &[text("c"), text("too long")]).is_err());
        assert_eq!(writing.execute("UPDATE shaped SET v = ?2 WHERE k = ?1", &[text("c"), text("ok")]).unwrap(), 1);
        // And one that ignores what it can't change, which UPDATE IGNORE would cut too.
        assert!(writing.execute("UPDATE OR IGNORE shaped SET k = ?2 WHERE k = ?1", &[text("c"), text("too long a key")]).is_err());
        assert_eq!(writing.execute("UPDATE OR IGNORE shaped SET k = ?2 WHERE k = ?1", &[text("c"), text("d")]).unwrap(), 1);
    }

    #[test]
    fn an_inserts_table_columns_and_places_are_read_off_it() {
        assert_eq!(
            insert_shape("INSERT OR IGNORE INTO \"members\" (did, role, at) VALUES (?1, 'admin', ?3)"),
            Some((Named { database: None, table: "members".to_string() }, vec![("did".to_string(), Some(0)), ("role".to_string(), None), ("at".to_string(), Some(2))]))
        );
        assert_eq!(insert_shape("SELECT 1"), None);
        assert_eq!(insert_shape("INSERT INTO t SELECT * FROM u"), None);
        // A shared server's table, as `renamed` writes it, is read with its database (WYV-60).
        assert_eq!(
            insert_shape("INSERT INTO \"wyvrn_x\".\"c9_members\" (did) VALUES (?1)").map(|(named, _)| named),
            Some(Named { database: Some("wyvrn_x".to_string()), table: "c9_members".to_string() })
        );
        // And an update's simple assignments.
        assert_eq!(
            update_shape("UPDATE \"wyvrn_x\".\"c9_members\" SET role = ?2, at = at + 1 WHERE did = ?1"),
            Some((Named { database: Some("wyvrn_x".to_string()), table: "c9_members".to_string() }, vec![("role".to_string(), Some(1)), ("at".to_string(), None)]))
        );
        // `UPDATE OR IGNORE` and MySQL's `UPDATE IGNORE` name the table after the word.
        for sql in ["UPDATE OR IGNORE bans SET did = ?2 WHERE did = ?1", "UPDATE IGNORE \"bans\" SET did = ?2 WHERE did = ?1"] {
            assert_eq!(update_shape(sql), Some((Named { database: None, table: "bans".to_string() }, vec![("did".to_string(), Some(1))])), "{sql}");
        }
    }

    use super::*;

    /// The MySQL server the tests were given, if they were given one.
    fn server() -> Option<String> {
        std::env::var("WYVRN_TEST_DATABASE_URL").ok().filter(|url| !url.is_empty())
    }

    const SCHEMA: Schema = Schema {
        sqlite: "CREATE TABLE IF NOT EXISTS things (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, size INTEGER NOT NULL, bytes BLOB, note TEXT)",
        mysql: "CREATE TABLE IF NOT EXISTS things (id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, name VARCHAR(255) NOT NULL UNIQUE, size BIGINT NOT NULL, bytes LONGBLOB, note TEXT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
    };

    #[test]
    fn a_statement_for_mysql_loses_its_numbers_and_keeps_their_order() {
        let (said, places) = for_mysql("UPDATE t SET a = ?2 WHERE b = ?1 AND c < ?2 AND d = '?3'");
        assert_eq!(said, "UPDATE t SET a = ? WHERE b = ? AND c < ? AND d = '?3'");
        assert_eq!(places, [1, 0, 1]);
        assert_eq!(for_mysql("INSERT OR IGNORE INTO t (a) VALUES (?1)").0, "INSERT IGNORE INTO t (a) VALUES (?)");
        assert_eq!(for_mysql("INSERT OR REPLACE INTO t (a) VALUES (?1)").0, "REPLACE INTO t (a) VALUES (?)");
    }

    #[test]
    fn a_shared_stores_tables_are_named_with_its_prefix_wherever_a_statement_names_one() {
        let alone = Naming { database: None, prefix: "c7_".into() };
        let shared = Naming { database: Some("hosted".into()), prefix: "c7_".into() };
        let cases = [
            ("SELECT a FROM posts WHERE b = 'FROM x' AND c IN (SELECT d FROM members)", r#"SELECT a FROM "c7_posts" WHERE b = 'FROM x' AND c IN (SELECT d FROM "c7_members")"#),
            ("INSERT OR IGNORE INTO \"keys\" (a) VALUES (?1)", r#"INSERT OR IGNORE INTO "c7_keys" (a) VALUES (?1)"#),
            ("UPDATE OR IGNORE roles SET a = 1", r#"UPDATE OR IGNORE "c7_roles" SET a = 1"#),
            ("DELETE FROM t", r#"DELETE FROM "c7_t""#),
            ("SELECT p.a FROM posts p LEFT JOIN reactions r ON r.post = p.id", r#"SELECT p.a FROM "c7_posts" p LEFT JOIN "c7_reactions" r ON r.post = p.id"#),
            ("SELECT COUNT(*) FROM (SELECT a FROM posts)", r#"SELECT COUNT(*) FROM (SELECT a FROM "c7_posts")"#),
            (
                "-- FROM nowhere\nCREATE TABLE IF NOT EXISTS packs (a TEXT);\nCREATE INDEX IF NOT EXISTS packs_owner ON packs (a)",
                "-- FROM nowhere\nCREATE TABLE IF NOT EXISTS \"c7_packs\" (a TEXT);\nCREATE INDEX IF NOT EXISTS \"c7_packs_owner\" ON \"c7_packs\" (a)",
            ),
            ("CREATE TABLE IF NOT EXISTS t (a INT, INDEX (a)) ENGINE=InnoDB", r#"CREATE TABLE IF NOT EXISTS "c7_t" (a INT, INDEX (a)) ENGINE=InnoDB"#),
        ];
        for (sql, expected) in cases {
            assert_eq!(renamed(sql, &alone), expected);
        }
        assert_eq!(renamed("SELECT a FROM posts", &shared), r#"SELECT a FROM "hosted"."c7_posts""#);
        // A table its columns are qualified with keeps its name, unless it has another.
        assert_eq!(
            renamed("SELECT reactions.emoji FROM reactions LEFT JOIN members ON members.did = reactions.did WHERE reactions.seq = ?1", &alone),
            r#"SELECT reactions.emoji FROM "c7_reactions" AS reactions LEFT JOIN "c7_members" AS members ON members.did = reactions.did WHERE reactions.seq = ?1"#
        );
        assert_eq!(renamed("SELECT r.a FROM reactions r WHERE reactions.b", &alone), r#"SELECT r.a FROM "c7_reactions" r WHERE reactions.b"#);
        assert_eq!(renamed("UPDATE posts SET a = 1 WHERE posts.b = 2", &alone), r#"UPDATE "c7_posts" AS posts SET a = 1 WHERE posts.b = 2"#);
        // Nothing else is touched: from, an ON of a join, a word that only looks like a table.
        assert_eq!(renamed("SELECT 'it''s' FROM t WHERE x = ?1", &alone), r#"SELECT 'it''s' FROM "c7_t" WHERE x = ?1"#);
    }

    #[test]
    fn two_stores_with_prefixes_share_a_sqlite_database_and_see_only_their_own() {
        // One file for both, as in a test: two connections to a shared in-memory database.
        let name = format!("file:shared_{}?mode=memory&cache=shared", scratch_name());
        let open = |prefix: &str| {
            let connection = rusqlite::Connection::open_with_flags(&name, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_CREATE | rusqlite::OpenFlags::SQLITE_OPEN_URI).unwrap();
            Db::sqlite(connection, &SCHEMA, Some(Naming { database: None, prefix: prefix.into() })).unwrap()
        };
        let (one, two) = (open("a_"), open("b_"));
        one.lock().execute("INSERT INTO things (name, size) VALUES (?1, 1)", params!["one's"]).unwrap();
        two.lock().execute("INSERT INTO things (name, size) VALUES (?1, 2)", params!["one's"]).unwrap();
        assert_eq!(one.lock().query_value::<i64>("SELECT size FROM things WHERE name = ?1", params!["one's"]).unwrap(), 1);
        assert_eq!(two.lock().query_value::<i64>("SELECT COUNT(*) FROM things", params![]).unwrap(), 1);
    }

    #[test]
    fn shared_mysql_stores_keep_apart_share_connections_and_are_each_one_services() {
        let Some(url) = server() else { return };
        let Location::MySql(url) = Location::parse(&url).unwrap() else { panic!("WYVRN_TEST_DATABASE_URL is for a MySQL server") };
        let server: mysql::Opts = mysql::OptsBuilder::from_opts(mysql_options(&url).unwrap()).db_name(None::<String>).into();
        let database = format!("wyvrn_test_{}", scratch_name());
        let one = Db::shared_with(server.clone(), &database, "c1_", &SCHEMA, "community").unwrap();
        let two = Db::shared_with(server.clone(), &database, "c2_", &SCHEMA, "community").unwrap();
        one.lock().execute("INSERT INTO things (name, size) VALUES (?1, 1)", params!["same"]).unwrap();
        two.lock().execute("INSERT INTO things (name, size) VALUES (?1, 2)", params!["same"]).unwrap();
        assert_eq!(one.lock().query_value::<i64>("SELECT size FROM things WHERE name = ?1", params!["same"]).unwrap(), 1);
        assert_eq!(two.lock().query_value::<i64>("SELECT size FROM things WHERE name = ?1", params!["same"]).unwrap(), 2);
        // Another service under the same prefix is refused, as on a database of its own.
        assert!(Db::shared_with(server.clone(), &database, "c1_", &SCHEMA, "stickers").is_err());
        assert!(Db::shared_with(server.clone(), &database, "c1-x", &SCHEMA, "community").is_err());

        // A transaction holds its connection; one that fails leaves nothing.
        let failed: Result<()> = one.lock().transaction(|session| {
            session.execute("UPDATE things SET size = 100", params![])?;
            Err(Error::Other("no".into()))
        });
        assert!(failed.is_err());
        assert_eq!(one.lock().query_value::<i64>("SELECT size FROM things", params![]).unwrap(), 1);

        // A connection killed under it: the statement is said again on another.
        let mut root = mysql::Conn::new(mysql_options(&url).unwrap()).unwrap();
        let connection: i64 = one.lock().query_value("SELECT CONNECTION_ID()", params![]).unwrap();
        root.query_drop(format!("KILL {connection}")).unwrap();
        assert_eq!(one.lock().query_value::<i64>("SELECT size FROM things", params![]).unwrap(), 1);
    }

    #[test]
    fn the_tables_a_statement_reads_and_writes_are_told() {
        assert_eq!(tables_read("SELECT a FROM things WHERE b = ?1"), vec!["things"]);
        assert_eq!(
            tables_read("SELECT did, (SELECT at FROM member_left WHERE member_left.did = members.did) FROM members JOIN roles r ON r.id = 1"),
            vec!["member_left", "members", "roles"]
        );
        assert_eq!(table_written("SELECT 1 FROM things"), None);
        assert_eq!(table_written("UPDATE things SET size = 1"), Some("things".into()));
        assert_eq!(table_written("INSERT OR REPLACE INTO settings (name, value) VALUES (?1, ?2)"), Some("settings".into()));
        assert_eq!(table_written("INSERT INTO \"things\" (name) VALUES (?1)"), Some("things".into()));
        assert_eq!(table_written("DELETE FROM things WHERE id = ?1"), Some("things".into()));
        // Anything else may change anything.
        assert_eq!(table_written("CREATE TABLE x (y TEXT)"), Some(String::new()));
    }

    #[test]
    fn answers_read_from_cached_tables_are_kept_until_this_process_writes_to_them() {
        let dir = std::env::temp_dir().join(format!("wyvrn-cache-test-{}", scratch_name()));
        let location = Location::Sqlite(dir.join("cache.sqlite"));
        let cached = Db::open(&location, &SCHEMA, "test").unwrap();
        cached.cache_reads(&["things"], Duration::from_secs(60));
        // Another process: what it writes is seen only once the answer expires.
        let other = Db::open(&location, &SCHEMA, "test").unwrap();
        let size = |db: &Db| db.lock().query_value::<i64>("SELECT size FROM things WHERE name = ?1", params!["a"]).unwrap();

        cached.lock().execute("INSERT INTO things (name, size) VALUES (?1, 1)", params!["a"]).unwrap();
        assert_eq!(size(&cached), 1);
        other.lock().execute("UPDATE things SET size = 2 WHERE name = ?1", params!["a"]).unwrap();
        assert_eq!(size(&cached), 1, "kept");
        assert_eq!(size(&other), 2);

        // This process's own write is seen at once.
        cached.lock().execute("UPDATE things SET size = 3 WHERE name = ?1", params!["a"]).unwrap();
        assert_eq!(size(&cached), 3);

        // Inside a transaction nothing is kept or read from what is kept, and what it
        // wrote is seen after, whether it was kept or undone.
        let mut session = cached.lock();
        let _: std::result::Result<(), Error> = session.transaction(|db| {
            db.execute("UPDATE things SET size = 4 WHERE name = ?1", params!["a"])?;
            assert_eq!(db.query_value::<i64>("SELECT size FROM things WHERE name = ?1", params!["a"])?, 4);
            Err(Error::Other("undone".into()))
        });
        drop(session);
        assert_eq!(size(&cached), 3);

        // A query reading a table not named is never kept.
        other.lock().execute("UPDATE things SET size = 5 WHERE name = ?1", params!["a"]).unwrap();
        assert_eq!(cached.lock().query_value::<i64>("SELECT COUNT(*) FROM sqlite_master WHERE name = ?1", params!["things"]).unwrap(), 1);

        // A write of this process's that changed no row lets go of nothing: the
        // other's 5 is still not seen.
        cached.lock().execute("DELETE FROM things WHERE name = ?1", params!["nobody"]).unwrap();
        cached.lock().execute("INSERT OR IGNORE INTO things (name, size) VALUES (?1, 9)", params!["a"]).unwrap();
        assert_eq!(size(&cached), 3, "kept");
        cached.lock().execute("UPDATE things SET size = 7 WHERE name = ?1", params!["a"]).unwrap();
        assert_eq!(size(&cached), 7);
        drop((cached, other));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_store_is_copied_whole_between_kinds_of_database_text_staying_text() {
        let dir = std::env::temp_dir().join(format!("wyvrn-copy-test-{}", scratch_name()));
        let (from, to) = (Location::Sqlite(dir.join("from.sqlite")), Location::Sqlite(dir.join("to.sqlite")));
        let source = Db::open(&from, &SCHEMA, "community").unwrap();
        source.lock().execute("INSERT INTO things (name, size, bytes) VALUES (?1, 1, ?2)", params!["ünï", [0u8, 255].as_slice()]).unwrap();
        source.lock().execute("INSERT INTO things (name, size, note) VALUES (?1, 2, ?2)", params!["two", "a note"]).unwrap();
        drop(source);
        let check = |location: &Location| {
            let db = Db::open(location, &SCHEMA, "community").unwrap();
            let mut session = db.lock();
            assert_eq!(session.tables().unwrap(), vec!["things".to_string()]);
            // Found by its text, so stored as text; the bytes as bytes.
            assert_eq!(session.query_value::<i64>("SELECT size FROM things WHERE name = ?1", params!["ünï"]).unwrap(), 1);
            assert_eq!(session.query_value::<Vec<u8>>("SELECT bytes FROM things WHERE size = 1", params![]).unwrap(), vec![0, 255]);
            // Numbering goes on after what was copied.
            assert_eq!(session.insert("INSERT INTO things (name, size) VALUES ('three', 3)", params![]).unwrap(), 3);
        };
        Db::open(&to, &SCHEMA, "community").unwrap();
        assert_eq!(copy_store(&from, &to, "community", &[]).unwrap(), vec![("things".to_string(), 2)]);
        check(&to);
        // Never over what is there.
        assert!(copy_store(&from, &to, "community", &[]).is_err());
        // Emptied again (a move that failed at a later store), it can be copied into.
        let wrote_three = |location: &Location| Db::open(location, &SCHEMA, "community").unwrap().lock().query_value::<i64>("SELECT COUNT(*) FROM things", params![]).unwrap();
        assert_eq!(wrote_three(&to), 3);
        empty_tables(&to, "community", &["things".to_string()]).unwrap();
        assert_eq!(wrote_three(&to), 0);
        copy_store(&from, &to, "community", &[]).unwrap();
        assert_eq!(wrote_three(&to), 2);

        // Into MySQL tables of its own, and back out, where there is a server.
        if let Some(url) = server() {
            let server = url.trim_end_matches('/').to_string();
            let shared = Location::Shared { server, database: format!("wyvrn_test_{}", scratch_name()), prefix: "c9_m_".into() };
            Db::open(&shared, &SCHEMA, "community").unwrap();
            copy_store(&from, &shared, "community", &[]).unwrap();
            let back = Location::Sqlite(dir.join("back.sqlite"));
            Db::open(&back, &SCHEMA, "community").unwrap();
            copy_store(&shared, &back, "community", &[]).unwrap();
            check(&back);
            check(&shared);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_url_says_where_and_is_printed_without_its_password() {
        assert_eq!(Location::parse("sqlite://data/x.sqlite").unwrap(), Location::Sqlite("data/x.sqlite".into()));
        let mysql = Location::parse("mariadb://wyvrn:hunter2@db:3306/community").unwrap();
        assert_eq!(mysql, Location::MySql("mysql://wyvrn:hunter2@db:3306/community".into()));
        assert_eq!(mysql.to_string(), "mysql://…@db:3306/community");
        assert!(Location::parse("postgres://x").is_err());
    }

    #[test]
    fn what_is_written_is_read_back_and_a_failed_transaction_leaves_nothing() {
        let db = Db::scratch(&SCHEMA).unwrap();
        let mut session = db.lock();
        let first = session.insert("INSERT INTO things (name, size, bytes, note) VALUES (?1, ?2, ?3, ?4)", params!["one", 1i64, [0u8, 255, 7].as_slice(), None::<String>]).unwrap();
        let second = session.insert("INSERT INTO things (name, size) VALUES (?1, ?2)", params!["Two — ünïcode 🐉", 2i64]).unwrap();
        assert_eq!((first, second), (1, 2));
        let read = session
            .query("SELECT name, size, bytes, note FROM things ORDER BY id", params![], |row| {
                Ok((row.get::<String>(0)?, row.get::<i64>(1)?, row.get::<Option<Vec<u8>>>(2)?, row.get::<Option<String>>(3)?))
            })
            .unwrap();
        assert_eq!(read[0], ("one".to_string(), 1, Some(vec![0, 255, 7]), None));
        assert_eq!(read[1].0, "Two — ünïcode 🐉");
        // Names are told apart by case, and an update says what it found.
        assert_eq!(session.query_value::<i64>("SELECT COUNT(*) FROM things WHERE name = ?1", params!["ONE"]).unwrap(), 0);
        assert_eq!(session.execute("UPDATE things SET size = ?2 WHERE name = ?1", params!["one", 1i64]).unwrap(), 1);
        assert_eq!(session.execute("INSERT OR IGNORE INTO things (name, size) VALUES (?1, ?2)", params!["one", 9i64]).unwrap(), 0);
        assert_eq!(session.query_value::<String>("SELECT 'a' || name FROM things WHERE id = ?1", params![1i64]).unwrap(), "aone");

        let failed: Result<()> = session.transaction(|session| {
            session.execute("UPDATE things SET size = 100 WHERE id = 1", params![])?;
            Err(Error::Other("no".into()))
        });
        assert!(failed.is_err());
        assert_eq!(session.query_value::<i64>("SELECT size FROM things WHERE id = 1", params![]).unwrap(), 1);
        assert!(session.query_row("SELECT name FROM things WHERE id = ?1", params![99i64], |row| row.get::<String>(0)).unwrap().is_none());
    }

    #[test]
    fn a_did_longer_than_most_keys_is_one_and_is_told_from_another_to_its_last_character() {
        const DIDS: Schema = Schema {
            sqlite: "CREATE TABLE IF NOT EXISTS dids (did TEXT PRIMARY KEY, n INTEGER NOT NULL)",
            mysql: "CREATE TABLE IF NOT EXISTS dids (did VARCHAR(3000) CHARACTER SET ascii COLLATE ascii_bin NOT NULL PRIMARY KEY, n BIGINT NOT NULL) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
        };
        let db = Db::scratch(&DIDS).unwrap();
        let mut session = db.lock();
        let long = format!("did:peer:4zQm{}", "a1B2".repeat(700));
        session.execute("INSERT INTO dids (did, n) VALUES (?1, 1)", params![long]).unwrap();
        session.execute("INSERT INTO dids (did, n) VALUES (?1, 2)", params![format!("{long}x")]).unwrap();
        assert!(session.execute("INSERT INTO dids (did, n) VALUES (?1, 3)", params![long]).is_err());
        assert_eq!(session.query_value::<i64>("SELECT n FROM dids WHERE did = ?1", params![long]).unwrap(), 1);
        assert_eq!(session.query_value::<i64>("SELECT COUNT(*) FROM dids WHERE did = ?1", params![long.to_uppercase()]).unwrap(), 0);
    }

    /// A long-form did:peer:4 of at least `length` characters, one of its own (`n`).
    fn long_did(length: usize, n: usize) -> String {
        let endpoint = format!("https://example.com/{n}?{}", "p".repeat(length * 3 / 4));
        let did = didcomm_resolver_peer::peer4::encode(serde_json::json!({ "service": [{ "id": "#didcomm", "type": "DIDCommMessaging", "serviceEndpoint": endpoint }] })).unwrap();
        assert!(did.len() >= length, "{}", did.len());
        did
    }

    #[test]
    fn a_long_form_did_peer_4_is_kept_by_its_short_form_and_read_back_long() {
        const DIDS: Schema = Schema {
            sqlite: "CREATE TABLE IF NOT EXISTS members (did TEXT NOT NULL PRIMARY KEY, role TEXT NOT NULL, became TEXT)",
            mysql: "CREATE TABLE IF NOT EXISTS members (did VARCHAR(3000) CHARACTER SET ascii COLLATE ascii_bin NOT NULL PRIMARY KEY, role VARCHAR(16) NOT NULL, became TEXT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
        };
        let dir = std::env::temp_dir().join(format!("wyvrn-long-forms-test-{}", scratch_name()));
        let mut places = vec![Location::Sqlite(dir.join("store.sqlite"))];
        if let Some(url) = server() {
            places.push(Location::Shared { server: url.trim_end_matches('/').to_string(), database: format!("wyvrn_test_{}", scratch_name()), prefix: "c3_".into() });
        }
        for location in places {
            let (before, both, huge) = (long_did(1_500, 1), long_did(1_200, 2), long_did(5_000, 3));
            let short = |did: &str| did_key(did).into_owned();
            let raw_dids = |db: &Db| db.lock().as_they_are(|s| s.query("SELECT did FROM members ORDER BY role", &[], |row| row.get::<String>(0))).unwrap();
            {
                // A store from before: long forms as they were, and one DID kept under both forms.
                let db = Db::open(&location, &DIDS, "test").unwrap();
                db.lock()
                    .as_they_are(|s| {
                        s.execute("DELETE FROM wyvrn_migrated", &[])?;
                        s.execute("INSERT INTO members (did, role, became) VALUES (?1, 'a', ?2)", params![before, both])?;
                        s.execute("INSERT INTO members (did, role) VALUES (?1, 'b')", params![both])?;
                        s.execute("INSERT INTO members (did, role) VALUES (?1, 'c')", params![short(&both)])
                    })
                    .unwrap();
            }
            let db = Db::open(&location, &DIDS, "test").unwrap();
            // Made short where it could be; the one already there under its short form left, and said.
            assert_eq!(raw_dids(&db), vec![short(&before), both.clone(), short(&both)]);
            assert_eq!(db.lock().as_they_are(|s| s.query_value::<String>("SELECT became FROM members WHERE role = 'a'", &[])).unwrap(), short(&both));
            assert_eq!(db.long_forms_left(), vec![(both.clone(), short(&both))]);
            assert!(db.long_forms_left().is_empty());
            // Found by either form, and read back long.
            let mut session = db.lock();
            for did in [&before, &short(&before)] {
                assert_eq!(session.query_value::<String>("SELECT did FROM members WHERE did = ?1", params![did]).unwrap(), before);
            }
            assert_eq!(session.query_value::<String>("SELECT became FROM members WHERE did = ?1", params![before]).unwrap(), both);
            // Something new, longer than any key, is kept short.
            session.execute("INSERT INTO members (did, role) VALUES (?1, 'd')", params![huge]).unwrap();
            assert_eq!(session.execute("UPDATE members SET became = ?2 WHERE did = ?1", params![huge, format!("{huge}#key-1")]).unwrap(), 1);
            assert_eq!(session.query_row("SELECT did, became FROM members WHERE role = 'd'", &[], |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?))).unwrap(), Some((huge.clone(), format!("{huge}#key-1"))));
            assert_eq!(session.as_they_are(|s| s.query_value::<String>("SELECT became FROM members WHERE role = 'd'", &[])).unwrap(), format!("{}#key-1", short(&huge)));
            // What is undone is written again the next time.
            let undone: Result<()> = session.transaction(|s| {
                s.execute("INSERT INTO members (did, role) VALUES (?1, 'e')", params![long_did(800, 4)])?;
                Err(Error::Other("no".into()))
            });
            assert!(undone.is_err());
            session.execute("INSERT INTO members (did, role) VALUES (?1, 'e')", params![long_did(800, 4)]).unwrap();
            drop(session);
            drop(db);
            // Opened again, nothing more is done; read in another process, the long forms are there.
            let db = Db::open(&location, &DIDS, "test").unwrap();
            assert!(db.long_forms_left().is_empty());
            long_forms::held().lock().unwrap().clear();
            let read = db.lock().query("SELECT did FROM members ORDER BY role", &[], |row| row.get::<String>(0)).unwrap();
            // (The row left long, and the one under its short form, both read as the long form.)
            assert_eq!(read, vec![before.clone(), both.clone(), both.clone(), huge.clone(), long_did(800, 4)]);
            // A copy carries them.
            let copy = Location::Sqlite(dir.join(format!("copy-{}.sqlite", scratch_name())));
            Db::open(&copy, &DIDS, "test").unwrap();
            copy_store(&location, &copy, "test", &[]).unwrap();
            long_forms::held().lock().unwrap().clear();
            let copied = Db::open(&copy, &DIDS, "test").unwrap().lock().query("SELECT did FROM members ORDER BY role", &[], |row| row.get::<String>(0)).unwrap();
            assert_eq!(copied, read);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_mysql_database_is_one_services_and_a_lost_connection_is_made_again() {
        let Some(url) = server() else { return };
        let Location::MySql(url) = Location::parse(&url).unwrap() else { panic!("WYVRN_TEST_DATABASE_URL is for a MySQL server") };
        let name = format!("wyvrn_test_{}", scratch_name());
        let mut root = mysql::Conn::new(mysql_options(&url).unwrap()).unwrap();
        root.query_drop(format!("CREATE DATABASE {name}")).unwrap();
        let options: mysql::Opts = mysql::OptsBuilder::from_opts(mysql_options(&url).unwrap()).db_name(Some(name)).into();

        let db = Db::mysql(options.clone(), &SCHEMA, "community").unwrap();
        // Opened again by the same service, as its own commands do; refused to another.
        assert!(Db::mysql(options.clone(), &SCHEMA, "community").is_ok());
        let refused = Db::mysql(options, &SCHEMA, "stickers").err().expect("another service's database").to_string();
        assert!(refused.contains("community") && refused.contains("stickers"), "{refused}");

        let mut session = db.lock();
        session.execute("INSERT INTO things (name, size) VALUES (?1, ?2)", params!["kept", 1i64]).unwrap();
        let connection: i64 = session.query_value("SELECT CONNECTION_ID()", params![]).unwrap();
        root.query_drop(format!("KILL {connection}")).unwrap();
        assert_eq!(session.query_value::<i64>("SELECT size FROM things WHERE name = ?1", params!["kept"]).unwrap(), 1);
        assert_ne!(session.query_value::<i64>("SELECT CONNECTION_ID()", params![]).unwrap(), connection);
    }

    #[test]
    fn an_index_added_to_a_schema_is_made_on_a_mysql_store_from_before_it_once() {
        let Some(url) = server() else { return };
        let Location::MySql(url) = Location::parse(&url).unwrap() else { panic!("WYVRN_TEST_DATABASE_URL is for a MySQL server") };
        let name = format!("wyvrn_test_{}", scratch_name());
        let mut root = mysql::Conn::new(mysql_options(&url).unwrap()).unwrap();
        root.query_drop(format!("CREATE DATABASE {name}")).unwrap();
        let options: mysql::Opts = mysql::OptsBuilder::from_opts(mysql_options(&url).unwrap()).db_name(Some(name.clone())).into();
        const INDEXED: Schema = Schema {
            sqlite: "",
            mysql: "CREATE TABLE IF NOT EXISTS things (id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, name VARCHAR(255) NOT NULL UNIQUE, size BIGINT NOT NULL, bytes LONGBLOB, note TEXT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
                -- Found by size.
                CREATE INDEX IF NOT EXISTS things_by_size ON things (size)",
        };
        drop(Db::mysql(options.clone(), &SCHEMA, "community").unwrap());
        // Opened with the index: made. Opened again: there already, and not an error.
        drop(Db::mysql(options.clone(), &INDEXED, "community").unwrap());
        drop(Db::mysql(options, &INDEXED, "community").unwrap());
        let indexes: Vec<String> = root
            .exec(
                "SELECT DISTINCT index_name FROM information_schema.statistics WHERE table_schema = ? AND table_name = 'things' AND index_name = 'things_by_size'",
                (name.clone(),),
            )
            .unwrap();
        assert_eq!(indexes, ["things_by_size"]);
        root.query_drop(format!("DROP DATABASE {name}")).unwrap();
    }

    /// What `grouped` holds to, on `db`; `apart`, if given, is the same tables
    /// over a connection of its own.
    fn grouped_on(db: &Db, apart: Option<&Db>) {
        let count = |db: &Db| db.lock().query_value::<i64>("SELECT COUNT(*) FROM things", params![]).unwrap();
        let size = |db: &Db, name: &str| db.lock().query_row("SELECT size FROM things WHERE name = ?1", params![name], |row| row.get::<i64>(0)).unwrap();
        let done: Result<&str> = db.grouped(|| {
            for n in 0..50i64 {
                db.lock().execute("INSERT INTO things (name, size) VALUES (?1, ?2)", params![format!("g{n}"), n])?;
            }
            // Not yet committed: seen here, not over another connection.
            assert_eq!(count(db), 50);
            if let Some(apart) = apart {
                assert_eq!(count(apart), 0);
            }
            // A transaction in it is still all or nothing.
            let failed: Result<()> = db.lock().transaction(|session| {
                session.execute("UPDATE things SET size = 100", params![])?;
                Err(Error::Other("no".into()))
            });
            assert!(failed.is_err());
            assert_eq!(size(db, "g7"), Some(7));
            db.lock().transaction(|session| session.execute("UPDATE things SET size = 70 WHERE name = 'g7'", params![]))?;
            // Grouped again, the same group.
            db.grouped(|| db.lock().execute("INSERT INTO things (name, size) VALUES ('inner', 1)", params![]))?;
            Ok("done")
        });
        assert_eq!(done.unwrap(), "done");
        assert_eq!(count(db), 51);
        assert_eq!(size(db, "g7"), Some(70));
        if let Some(apart) = apart {
            assert_eq!(count(apart), 51);
        }
        // Failed: what it said is kept, as without grouping; and afterwards it's as
        // before, each statement committed by itself.
        let failed: Result<()> = db.grouped(|| {
            db.lock().execute("INSERT INTO things (name, size) VALUES ('before failing', 1)", params![])?;
            Err(Error::Other("no".into()))
        });
        assert!(failed.is_err());
        db.lock().execute("INSERT INTO things (name, size) VALUES ('after', 1)", params![]).unwrap();
        if let Some(apart) = apart {
            assert_eq!(size(apart, "before failing"), Some(1));
            assert_eq!(size(apart, "after"), Some(1));
        }
        // Another thread grouping meanwhile waits for this one, then has its own.
        std::thread::scope(|scope| {
            db.grouped(|| {
                let other = scope.spawn(|| db.grouped(|| db.lock().execute("INSERT INTO things (name, size) VALUES ('other thread', 1)", params![])));
                std::thread::sleep(Duration::from_millis(100));
                db.lock().execute("INSERT INTO things (name, size) VALUES ('this thread', 1)", params![])?;
                Ok::<_, Error>(other)
            })
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        });
        assert_eq!(size(db, "other thread"), Some(1));
        assert_eq!(size(db, "this thread"), Some(1));
    }

    #[test]
    fn grouped_statements_are_committed_together_a_transaction_in_them_still_all_or_nothing() {
        grouped_on(&Db::scratch(&SCHEMA).unwrap(), None);
        let Some(url) = server() else { return };
        let Location::MySql(url) = Location::parse(&url).unwrap() else { panic!("WYVRN_TEST_DATABASE_URL is for a MySQL server") };
        // A database of its own, over one connection.
        let name = format!("wyvrn_test_{}", scratch_name());
        mysql::Conn::new(mysql_options(&url).unwrap()).unwrap().query_drop(format!("CREATE DATABASE {name}")).unwrap();
        let options: mysql::Opts = mysql::OptsBuilder::from_opts(mysql_options(&url).unwrap()).db_name(Some(name)).into();
        let (db, apart) = (Db::mysql(options.clone(), &SCHEMA, "community").unwrap(), Db::mysql(options, &SCHEMA, "community").unwrap());
        grouped_on(&db, Some(&apart));
        // A shared server, over a pool.
        let server: mysql::Opts = mysql::OptsBuilder::from_opts(mysql_options(&url).unwrap()).db_name(None::<String>).into();
        let database = format!("wyvrn_test_{}", scratch_name());
        let db = Db::shared_with(server.clone(), &database, "c1_", &SCHEMA, "community").unwrap();
        let apart = Db::shared_with(server, &database, "c1_", &SCHEMA, "community").unwrap();
        grouped_on(&db, Some(&apart));
    }

    #[test]
    fn a_schema_says_which_tables_it_makes() {
        let sql = "CREATE TABLE IF NOT EXISTS communities (name TEXT);\n-- a note\nCREATE TABLE create_codes(code TEXT); CREATE INDEX IF NOT EXISTS x ON communities (name)";
        assert_eq!(schema_tables(sql), ["communities", "create_codes"]);
    }

    #[test]
    fn a_store_sharing_its_database_with_prefixed_stores_shortens_its_own_tables_alone() {
        const HOST: Schema = Schema {
            sqlite: "CREATE TABLE IF NOT EXISTS communities (owner TEXT NOT NULL PRIMARY KEY)",
            mysql: "CREATE TABLE IF NOT EXISTS communities (owner VARCHAR(3000) CHARACTER SET ascii COLLATE ascii_bin NOT NULL PRIMARY KEY) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
        };
        const MEMBERS: Schema = Schema {
            sqlite: "CREATE TABLE IF NOT EXISTS members (did TEXT NOT NULL PRIMARY KEY)",
            mysql: "CREATE TABLE IF NOT EXISTS members (did VARCHAR(3000) CHARACTER SET ascii COLLATE ascii_bin NOT NULL PRIMARY KEY) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
        };
        let Some(url) = server() else { return eprintln!("no WYVRN_TEST_DATABASE_URL: skipped") };
        let url = url.trim_end_matches('/').to_string();
        let database = format!("wyvrn_test_{}", scratch_name());
        let member = long_did(1_300, 7);
        let short = did_key(&member).into_owned();
        // A community's store from before the shortening: a long form in its rows.
        {
            let community = Db::open(&Location::Shared { server: url.clone(), database: database.clone(), prefix: "c3_m_".into() }, &MEMBERS, "community").unwrap();
            community
                .lock()
                .as_they_are(|s| {
                    s.execute("DELETE FROM wyvrn_migrated", &[])?;
                    s.execute("INSERT INTO members (did) VALUES (?1)", params![member])
                })
                .unwrap();
        }
        // The host's own store, in the same database, opened first.
        let host = Db::open(&Location::MySql(format!("{url}/{database}")), &HOST, "community-host").unwrap();
        let raw = |db: &Db, sql: &str| db.lock().as_they_are(|s| s.query(sql, &[], |row| row.get::<String>(0))).unwrap();
        assert!(raw(&host, "SELECT short_form FROM wyvrn_long_forms").is_empty(), "the host's own tables alone");
        long_forms::held().lock().unwrap().clear();
        let community = Db::open(&Location::Shared { server: url.clone(), database: database.clone(), prefix: "c3_m_".into() }, &MEMBERS, "community").unwrap();
        assert_eq!(raw(&community, "SELECT did FROM members"), [short.clone()]);
        assert_eq!(raw(&community, "SELECT short_form FROM wyvrn_long_forms"), [short.clone()]);
        long_forms::held().lock().unwrap().clear();
        assert_eq!(community.lock().query_value::<String>("SELECT did FROM members", &[]).unwrap(), member);
    }

    #[test]
    fn a_store_takes_up_the_long_forms_another_wrote_down_for_it_once() {
        const MEMBERS: Schema = Schema {
            sqlite: "CREATE TABLE IF NOT EXISTS members (did TEXT NOT NULL PRIMARY KEY)",
            mysql: "CREATE TABLE IF NOT EXISTS members (did VARCHAR(3000) CHARACTER SET ascii COLLATE ascii_bin NOT NULL PRIMARY KEY) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
        };
        let member = long_did(1_100, 8);
        let short = did_key(&member).into_owned();
        let (community, registry) = (Db::scratch(&MEMBERS).unwrap(), Db::scratch(&MEMBERS).unwrap());
        // Kept short here, its long form written down in the other store alone.
        community.lock().as_they_are(|s| s.execute("INSERT INTO members (did) VALUES (?1)", params![short])).unwrap();
        registry.lock().execute("INSERT INTO members (did) VALUES (?1)", params![member]).unwrap();
        long_forms::held().lock().unwrap().clear();
        assert_eq!(community.lock().query_value::<String>("SELECT did FROM members", &[]).unwrap(), short, "unknown here");
        assert_eq!(community.adopt_long_forms(&registry).unwrap(), 1);
        long_forms::held().lock().unwrap().clear();
        assert_eq!(community.lock().query_value::<String>("SELECT did FROM members", &[]).unwrap(), member);
        assert_eq!(community.adopt_long_forms(&registry).unwrap(), 0, "once");
    }

    #[test]
    fn a_long_form_is_learned_by_a_store_that_had_only_its_short_form() {
        const MEMBERS: Schema = Schema {
            sqlite: "CREATE TABLE IF NOT EXISTS members (did TEXT NOT NULL PRIMARY KEY)",
            mysql: "CREATE TABLE IF NOT EXISTS members (did VARCHAR(3000) CHARACTER SET ascii COLLATE ascii_bin NOT NULL PRIMARY KEY) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
        };
        let member = long_did(1_000, 9);
        let short = did_key(&member).into_owned();
        let db = Db::scratch(&MEMBERS).unwrap();
        db.lock().as_they_are(|s| s.execute("INSERT INTO members (did) VALUES (?1)", params![short])).unwrap();
        assert!(is_short_form(&short) && !is_short_form(&member) && !is_short_form(&format!("{short}#key-1")));
        db.learn_long_form(&member).unwrap();
        long_forms::held().lock().unwrap().clear();
        assert_eq!(db.lock().query_value::<String>("SELECT did FROM members", &[]).unwrap(), member);
    }
}
