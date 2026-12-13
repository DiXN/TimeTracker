extern crate log;
extern crate lazy_static;
#[macro_use]
extern crate rust_embed;

use std::error::Error;
use std::fs;
use std::process;
use std::sync::{Arc, RwLock};

use env_logger::{Builder, Env};

use serde_derive::Deserialize;

mod error;
mod receive_types;
mod structs;
mod time_tracking;
mod args;

#[cfg(feature = "firebase")]
mod firebase;
#[cfg(feature = "firebase")]
use crate::firebase::FirebaseClient;

mod restable;

mod hook;
mod rpc;

#[cfg(any(feature = "psql", feature = "memory"))]
mod seaorm_client;
#[cfg(any(feature = "psql", feature = "memory"))]
use crate::seaorm_client::SeaORMClient;

#[cfg(any(feature = "psql", feature = "memory"))]
mod entities;

#[cfg(any(feature = "psql", feature = "memory"))]
mod seaorm_queries;

#[cfg(any(feature = "psql", feature = "memory"))]
mod migration;

// Test modules - always available for testing
mod test_client;
mod test_db;

mod native;
use crate::native::{autostart, init_tray};

#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
mod linux;
mod websocket;

#[derive(RustEmbed)]
#[folder = "resource/"]
pub struct Asset;

#[derive(Deserialize)]
struct Config {
    #[cfg(feature = "firebase")]
    firebase: Option<Firebase>,
    #[cfg(feature = "psql")]
    postgres: Option<Postgres>,
    // Time tracking delay settings
    #[serde(default)]
    time_tracking: time_tracking::TimeTrackingConfig,
    // When using SQLite feature without psql or firebase, we still need a valid struct
    #[cfg(all(feature = "memory", not(any(feature = "firebase", feature = "psql"))))]
    _dummy: Option<String>, // Placeholder to make the struct valid
}

#[cfg(feature = "firebase")]
#[derive(Deserialize)]
struct Firebase {
    url: String,
    key: String,
}

#[cfg(feature = "firebase")]
impl AsRef<Firebase> for Firebase {
    fn as_ref(&self) -> &Firebase {
        self
    }
}

#[cfg(feature = "psql")]
#[derive(Deserialize)]
struct Postgres {
    user: String,
    url: String,
    password: Option<String>,
    database: Option<String>,
}

#[cfg(feature = "psql")]
impl AsRef<Postgres> for Postgres {
    fn as_ref(&self) -> &Postgres {
        self
    }
}

async fn handle_client<T>(
    client: T,
    config: time_tracking::TimeTrackingConfig,
    subcommand: Option<args::SubCommand>,
) -> Result<(), Box<dyn Error>>
where
    T: restable::Restable + Clone + Sync + Send + 'static,
{
    if let Some(args::SubCommand::Add(add_args)) = subcommand {
        let client_arc = Arc::new(RwLock::new(client));
        time_tracking::add_process(&add_args.process_name, &add_args.path, None, &client_arc).await?;
        return Ok(());
    }

    time_tracking::init(client, config).await
}

#[cfg(feature = "firebase")]
fn init_client(config: Config, args: args::Args) -> Result<(), Box<dyn Error>> {
    let url = config.firebase.as_ref().map(|f| &f.url);
    let key = config.firebase.as_ref().map(|f| &f.key);

    let firebase_client = match (url, key) {
        (Some(url), Some(key)) => FirebaseClient::new(url, key),
        _ => panic!("Missing credentials."),
    };

    let rt = tokio::runtime::Runtime::new()?;

    rt.block_on(handle_client(
        firebase_client,
        config.time_tracking,
        args.subcommand,
    ))
}

#[cfg(feature = "psql")]
fn init_client(config: Config, args: args::Args) -> Result<(), Box<dyn Error>> {
    let url = config.postgres.as_ref().map(|p| &p.url);
    let user = config.postgres.as_ref().map(|p| &p.user);
    let password = config.postgres.as_ref().and_then(|p| p.password.as_ref());
    let database = config.postgres.as_ref().and_then(|p| p.database.as_ref());

    let credentials = match (user, url, password, database) {
        (Some(user), Some(url), None, None) => (format!("postgres://{}@{}:5432", user, url), None),
        (Some(user), Some(url), Some(password), None) => (
            format!("postgres://{}:{}@{}:5432", user, password, url),
            None,
        ),
        (Some(user), Some(url), None, Some(database)) => {
            (format!("postgres://{}@{}:5432", user, url), Some(database))
        }
        (Some(user), Some(url), Some(password), Some(database)) => (
            format!("postgres://{}:{}@{}:5432", user, password, url),
            Some(database),
        ),
        _ => panic!("Missing credentials."),
    };

    let db_url = if let Some(db) = credentials.1 {
        format!("{}/{}", credentials.0, db)
    } else {
        format!("{}/{}", credentials.0, "time_tracker")
    };

    // Create a runtime for async operations
    let rt = tokio::runtime::Runtime::new()?;

    let seaorm_client = rt.block_on(async {
        let client = SeaORMClient::new(&db_url).await?;

        // Run migrations
        use sea_orm_migration::MigratorTrait;
        crate::migration::Migrator::up(&*client.connection, None).await?;

        Ok::<SeaORMClient, Box<dyn Error>>(client)
    })?;

    rt.block_on(handle_client(
        seaorm_client,
        config.time_tracking,
        args.subcommand,
    ))
}

#[cfg(feature = "memory")]
fn init_client(config: Config, args: args::Args) -> Result<(), Box<dyn Error>> {
    let rt = tokio::runtime::Runtime::new()?;

    let seaorm_client = rt.block_on(async {
        // Connect to an in-memory SQLite database
        let mut opt = sea_orm::ConnectOptions::new("sqlite:///tmp/tt.sqlite?mode=rwc".to_owned());
        opt.max_connections(100)
            .min_connections(5)
            .sqlx_logging(false)
            .connect_timeout(Duration::from_secs(8))
            .idle_timeout(Duration::from_secs(8));

        let db = sea_orm::Database::connect(opt).await?;
        let db_connection = std::sync::Arc::new(db);

        // Create a SeaORMClient with the in-memory database connection
        let client = SeaORMClient::new_with_connection(db_connection.clone());

        // Run migrations
        use sea_orm_migration::MigratorTrait;
        crate::migration::Migrator::up(&*client.connection, None).await?;

        Ok::<SeaORMClient, Box<dyn Error>>(client)
    })?;

    rt.block_on(handle_client(
        seaorm_client,
        config.time_tracking,
        args.subcommand,
    ))
}

#[cfg(not(any(feature = "firebase", feature = "psql", feature = "memory")))]
fn init_client(_config: Config, _args: args::Args) -> Result<(), Box<dyn Error>> {
    // Default implementation when no features are enabled
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let env = Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info");

    Builder::from_env(env).init();

    let args: args::Args = argh::from_env();

    autostart()?;
    init_tray();

    if args.memory {
        #[cfg(feature = "memory")]
        {
            let config = Config {
                #[cfg(feature = "firebase")]
                firebase: None,
                #[cfg(feature = "psql")]
                postgres: None,
                time_tracking: time_tracking::TimeTrackingConfig::default(),
                #[cfg(all(feature = "memory", not(any(feature = "firebase", feature = "psql"))))]
                _dummy: None,
            };
            init_client(config, args)?;
        }
        #[cfg(not(feature = "memory"))]
        {
            eprintln!("Error: Memory feature not enabled. Please compile with --features memory");
            process::exit(1);
        }
    } else {
        let config = fs::read_to_string("env.toml")?;
        let config: Config = toml::from_str(&config)?;
        init_client(config, args)?;
    }

    Ok(())
}
