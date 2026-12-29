use std::path::PathBuf;

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "datagrep",
    version,
    about = "Query, export and browse databases from the terminal, using the same engine as the datagrep app"
)]
pub struct Cli {
    /// Log debug output to stderr (RUST_LOG overrides the filter)
    #[arg(long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run statements against a saved connection and print the rows
    #[command(after_help = QUERY_EXAMPLES)]
    Query(QueryArgs),
    /// Write the complete result of a query to a file, without the soft row cap
    Export(ExportArgs),
    /// Add, inspect and remove saved connections
    Profiles {
        #[command(subcommand)]
        command: ProfilesCommand,
    },
    /// List the objects in a connection (databases, schemas, tables) or describe one
    Catalog(CatalogArgs),
    /// Show or search the queries you have run
    History {
        #[command(subcommand)]
        command: HistoryCommand,
    },
    /// Show where datagrep keeps its data, which drivers are loaded, and check a profile's secret
    Doctor(DoctorArgs),
    /// List and install the optional database engines
    Engines {
        #[command(subcommand)]
        command: EnginesCommand,
    },
}

const QUERY_EXAMPLES: &str = "\
Examples:
  datagrep query --profile local -c 'select 1'
  datagrep query --profile local -f report.sql --format json | jq
  cat report.sql | datagrep query --profile local -";

const PROFILE_URLS: &str = "\
Accepted URLs:
  sqlite:///path/to/file.db   or   :memory:
  postgres://user:password@host:5432/dbname   (postgresql:// also works)
  oracle://  clickhouse://  trino://  cassandra://  neo4j:// or bolt://  etcd://
  snowflake://  bigquery://   (run `datagrep engines install <id>` before querying)

A password in the URL is moved to the OS keychain and never stored in the profile.";

const SAFETY_LEVELS: &str = "\
Levels:
  silent       run everything without asking (the default)
  warn_all     every statement needs --acknowledge
  warn_writes  statements that are not reads need --acknowledge
  auth_all     every statement needs --confirm <connection-name>
  auth_writes  statements that are not reads need --confirm <connection-name>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
    Ndjson,
    Csv,
    Tsv,
}

#[derive(Debug, Parser)]
#[command(group(
    ArgGroup::new("input")
        .args(["file", "command", "stdin"])
        .multiple(false)
))]
pub struct QueryArgs {
    /// Saved connection to run against (see `datagrep profiles list`)
    #[arg(long)]
    pub profile: String,

    /// Read the statements from FILE
    #[arg(short = 'f', long = "file", value_name = "FILE")]
    pub file: Option<PathBuf>,

    /// Run these statements
    #[arg(short = 'c', long = "command", value_name = "SQL")]
    pub command: Option<String>,

    /// Read the statements from stdin
    #[arg(value_name = "-")]
    pub stdin: Option<StdinMarker>,

    /// Output format
    #[arg(long, value_enum, default_value_t = OutputFormat::Table)]
    pub format: OutputFormat,

    /// Stop each statement after N rows (an @limit directive in the script wins)
    #[arg(long, value_name = "N")]
    pub limit: Option<u64>,

    /// Cancel each statement after this long, e.g. 500ms, 30s, 5m (an @timeout directive wins)
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<String>,

    /// Write the output to FILE instead of stdout
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub out: Option<PathBuf>,

    #[command(flatten)]
    pub safety: SafetyArgs,
}

// A terminal's ceremony for clearing a rung: typing the connection name, as the GUIs ask.
#[derive(Debug, Default, Parser)]
pub struct SafetyArgs {
    /// Run statements this connection's safety level warns about (warn_all, warn_writes)
    #[arg(long)]
    pub acknowledge: bool,

    /// Run statements this connection's safety level guards (auth_all, auth_writes); type the connection's name
    #[arg(long, value_name = "CONNECTION-NAME")]
    pub confirm: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdinMarker;

impl std::str::FromStr for StdinMarker {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "-" {
            Ok(StdinMarker)
        } else {
            Err(format!(
                "unexpected positional argument `{s}` (did you mean -f {s} or -c {s}?)"
            ))
        }
    }
}

#[derive(Debug, Parser)]
pub struct ExportArgs {
    /// Saved connection to run against (see `datagrep profiles list`)
    #[arg(long)]
    pub profile: String,

    /// Read the statements from FILE
    #[arg(short = 'f', long = "file", value_name = "FILE")]
    pub file: Option<PathBuf>,

    /// Run these statements
    #[arg(short = 'c', long = "command", value_name = "SQL")]
    pub command: Option<String>,

    /// Output format
    #[arg(long, value_enum, default_value_t = OutputFormat::Csv)]
    pub format: OutputFormat,

    /// File to write
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub out: PathBuf,

    /// Stop each statement after N rows
    #[arg(long, value_name = "N")]
    pub limit: Option<u64>,

    /// Stop after this long, e.g. 500ms, 30s, 5m; the file is then incomplete
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<String>,

    #[command(flatten)]
    pub safety: SafetyArgs,
}

#[derive(Debug, Subcommand)]
pub enum ProfilesCommand {
    /// List saved connections
    List,
    /// Save a connection from a URL
    #[command(after_help = PROFILE_URLS)]
    Add {
        /// Name to refer to the connection by
        name: String,
        /// Connection URL
        url: String,
    },
    /// Delete a saved connection and its keychain secret
    Remove {
        /// Connection name
        name: String,
    },
    /// Print a connection's settings (the secret is masked)
    Show {
        /// Connection name
        name: String,
    },
    /// Show a connection's safety level, or set it
    #[command(after_help = SAFETY_LEVELS)]
    Safety {
        /// Connection name
        name: String,
        /// New level; omit to print the current one
        #[arg(value_name = "LEVEL")]
        level: Option<String>,
    },
    /// Export connections, folders and tunnels as TOML (secret values stay in the keychain)
    Export {
        /// Write to FILE instead of stdout
        #[arg(short = 'o', long = "out", value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Import a TOML file written by `profiles export`
    Import {
        /// TOML file to read
        file: PathBuf,
        /// Add and update entries, keep the rest (the default)
        #[arg(long, group = "strategy")]
        merge: bool,
        /// Also remove entries that are not in the file
        #[arg(long, group = "strategy")]
        replace: bool,
        /// Accept exec: and env: secret refs in the file, which run a command or read the environment on connect
        #[arg(long)]
        trust_secret_refs: bool,
    },
}

#[derive(Debug, Parser)]
pub struct CatalogArgs {
    /// Saved connection to browse
    #[arg(long)]
    pub profile: String,

    /// Object to list the children of, one part per argument (e.g. mydb public); omit for the top level
    pub path: Vec<String>,

    /// Describe one object instead, as a dotted path (e.g. mydb.public.users)
    #[arg(long, value_name = "PATH")]
    pub describe: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum HistoryCommand {
    /// Show the most recent queries
    List {
        /// How many to show
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Only queries run on this connection
        #[arg(long)]
        profile: Option<String>,
    },
    /// Full-text search of past queries
    Search {
        /// Words to search for
        text: String,
        /// How many to show
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Only queries run on this connection
        #[arg(long)]
        profile: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnginesCommand {
    /// List the optional engines and whether each is installed
    List,
    /// Download an engine and check it against the SHA-256 it was built with
    Install {
        /// Engine id, as shown by `datagrep engines list`
        id: String,
    },
}

#[derive(Debug, Parser)]
pub struct DoctorArgs {
    /// Also check that this connection's secret can be read
    #[arg(long)]
    pub profile: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_internally_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn query_defaults_to_table_format() {
        let cli = Cli::parse_from(["datagrep", "query", "--profile", "p", "-c", "select 1"]);
        let Command::Query(args) = cli.command else {
            panic!("expected Query");
        };
        assert_eq!(args.format, OutputFormat::Table);
        assert_eq!(args.command.as_deref(), Some("select 1"));
    }

    #[test]
    fn query_rejects_both_file_and_command() {
        let err = Cli::try_parse_from([
            "datagrep",
            "query",
            "--profile",
            "p",
            "-f",
            "q.sql",
            "-c",
            "select 1",
        ])
        .unwrap_err();
        assert_eq!(err.exit_code(), 2, "usage errors are exit code 2");
    }

    #[test]
    fn profiles_add_parses_name_and_url() {
        let cli = Cli::parse_from([
            "datagrep",
            "profiles",
            "add",
            "staging",
            "postgres://user@host/db",
        ]);
        let Command::Profiles {
            command: ProfilesCommand::Add { name, url },
        } = cli.command
        else {
            panic!("expected Profiles Add");
        };
        assert_eq!(name, "staging");
        assert_eq!(url, "postgres://user@host/db");
    }

    fn long_help(path: &[&str]) -> String {
        let mut cmd = Cli::command();
        let mut sub = &mut cmd;
        for name in path {
            sub = sub.find_subcommand_mut(name).expect("subcommand exists");
        }
        sub.render_long_help().to_string()
    }

    #[test]
    fn profiles_add_help_lists_every_engine_url_scheme() {
        let help = long_help(&["profiles", "add"]);
        for scheme in ["sqlite://", ":memory:", "postgres://", "postgresql://"] {
            assert!(help.contains(scheme), "missing {scheme}");
        }
        for m in datagrep_drv_sidecar::ENGINES {
            for scheme in m.url_schemes.iter().filter(|s| !s.contains('+')) {
                assert!(
                    help.contains(&format!("{scheme}://")),
                    "missing {scheme}://"
                );
            }
        }
    }

    #[test]
    fn profiles_safety_help_lists_every_level() {
        let help = long_help(&["profiles", "safety"]);
        for level in datagrep_api::safety::SafetyLevel::ALL {
            assert!(help.contains(level.as_str()), "missing {level}");
        }
    }

    #[test]
    fn every_command_and_argument_has_help() {
        fn walk(cmd: &clap::Command, path: &str, missing: &mut Vec<String>) {
            for arg in cmd.get_arguments() {
                if arg.get_help().is_none() && !matches!(arg.get_id().as_str(), "help" | "version")
                {
                    missing.push(format!("{path} {}", arg.get_id()));
                }
            }
            for sub in cmd.get_subcommands().filter(|s| s.get_name() != "help") {
                let sub_path = format!("{path} {}", sub.get_name());
                if sub.get_about().is_none() {
                    missing.push(sub_path.clone());
                }
                walk(sub, &sub_path, missing);
            }
        }
        let mut missing = Vec::new();
        walk(&Cli::command(), "datagrep", &mut missing);
        assert!(missing.is_empty(), "no help text: {missing:?}");
    }

    #[test]
    fn engines_install_parses_the_engine_id() {
        let cli = Cli::parse_from(["datagrep", "engines", "install", "oracle"]);
        let Command::Engines {
            command: EnginesCommand::Install { id },
        } = cli.command
        else {
            panic!("expected Engines Install");
        };
        assert_eq!(id, "oracle");
    }
}
