use clap::{Parser, Subcommand};
use ctxmap::{commands, logger, model};
use std::path::{Path, PathBuf};
use std::process;

#[derive(Parser)]
#[command(
    name = "ctxmap",
    version,
    about = "Fast offline multi-language codebase context mapper and memory CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate a dense structural overview map of a repository
    #[command(visible_alias = "overview")]
    Map {
        /// Repository path (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Target token budget
        #[arg(long, default_value_t = model::DEFAULT_MAP_BUDGET_TOKENS)]
        budget: usize,
        /// Maximum directory tree depth
        #[arg(long, default_value_t = 3)]
        depth: usize,
        /// Filter files by directory prefix
        #[arg(long)]
        dir: Option<String>,
        /// Filter files by language name
        #[arg(long)]
        lang: Option<String>,
        /// Force full re-parse and graph rebuild
        #[arg(long)]
        rebuild: bool,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Pack query-ranked files, symbols, graph edges, notes, and code excerpts
    #[command(visible_alias = "ctx")]
    Pack {
        /// Natural-language or symbol search query
        query: String,
        /// Repository path (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Target token budget
        #[arg(long, default_value_t = model::DEFAULT_PACK_BUDGET_TOKENS)]
        budget: usize,
        /// Maximum number of direct-hit files to keep before 1-hop expansion
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Filter files by directory prefix
        #[arg(long)]
        dir: Option<String>,
        /// Filter files by language name
        #[arg(long)]
        lang: Option<String>,
        /// Omit source code excerpts (signatures & graph only)
        #[arg(long)]
        no_code: bool,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Inspect a single file or symbol in depth (file path, suffix, symbol, or file:symbol)
    #[command(visible_alias = "show")]
    Focus {
        /// Target file or symbol
        target: String,
        /// Repository path (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Include numbered source body for file targets
        #[arg(long)]
        body: bool,
        /// Target token budget
        #[arg(long, default_value_t = model::DEFAULT_FOCUS_BUDGET_TOKENS)]
        budget: usize,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Compute reverse-dependency blast radius for a file or symbol
    #[command(visible_alias = "deps")]
    Impact {
        /// Target file or symbol
        target: String,
        /// Repository path (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Maximum hop depth (1..=6)
        #[arg(long, default_value_t = 3)]
        depth: usize,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Find shortest dependency/reference path between two files or symbols
    Trace {
        /// Source file or symbol
        from: String,
        /// Destination file or symbol
        to: String,
        /// Repository path (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Allow traversing import/ref edges in either direction
        #[arg(long)]
        undirected: bool,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Show git branch, dirty symbol-level changes, recent commits, and churn hotspots
    #[command(visible_alias = "diff")]
    Git {
        /// Repository path (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Maximum number of recent commits
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Compare working tree against a git ref/commit
        #[arg(long)]
        since: Option<String>,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Manage persistent architectural/warning notes stored per repository
    Note {
        #[command(subcommand)]
        action: NoteCommands,
    },

    /// Show repository index, cache, and git status
    Status {
        /// Repository path (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Inspect, clean, or rebuild SQLite caches
    Cache {
        #[command(subcommand)]
        action: CacheCommands,
    },
}

#[derive(Subcommand)]
enum NoteCommands {
    /// Add a persistent note attached to `repo`, a file, or a symbol
    Add {
        /// Target (`repo`, file path, symbol, or `file:symbol`)
        target: String,
        /// Note text
        #[arg(required = true, num_args = 1..)]
        body: Vec<String>,
        /// Note category (e.g. arch, warn, gotcha, todo, pin)
        #[arg(long, default_value = "arch")]
        kind: String,
        /// Repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
    },

    /// List notes (optionally filtered by target)
    List {
        /// Optional target filter
        target: Option<String>,
        /// Repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Search notes using FTS5 and substring matching
    Search {
        /// Search query
        query: String,
        /// Repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Remove a note by numeric ID
    Rm {
        /// Note ID
        id: i64,
        /// Repository path
        #[arg(short, long, default_value = ".")]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum CacheCommands {
    /// List all cached repositories
    List {
        /// Output JSON instead of compact text
        #[arg(long)]
        json: bool,
    },

    /// Remove cache for one repository or all repositories
    Clean {
        /// Repository path (defaults to current directory unless --all)
        path: Option<PathBuf>,
        /// Remove every cached repository database
        #[arg(long)]
        all: bool,
    },

    /// Force full index & graph rebuild for a repository
    Rebuild {
        /// Repository path (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,
    },
}

fn run() -> Result<String, String> {
    let cli = Cli::parse();

    match cli.command {
        None => commands::run_map(
            Path::new("."),
            model::DEFAULT_MAP_BUDGET_TOKENS,
            3,
            None,
            None,
            false,
            false,
        ),
        Some(Commands::Map {
            path,
            budget,
            depth,
            dir,
            lang,
            rebuild,
            json,
        }) => commands::run_map(
            &path,
            budget,
            depth,
            dir.as_deref(),
            lang.as_deref(),
            rebuild,
            json,
        ),
        Some(Commands::Pack {
            query,
            path,
            budget,
            top,
            dir,
            lang,
            no_code,
            json,
        }) => commands::run_pack(
            &path,
            &query,
            budget,
            top,
            dir.as_deref(),
            lang.as_deref(),
            no_code,
            json,
        ),
        Some(Commands::Focus {
            target,
            path,
            body,
            budget,
            json,
        }) => commands::run_focus(&path, &target, body, budget, json),
        Some(Commands::Impact {
            target,
            path,
            depth,
            json,
        }) => commands::run_impact(&path, &target, depth, json),
        Some(Commands::Trace {
            from,
            to,
            path,
            undirected,
            json,
        }) => commands::run_trace(&path, &from, &to, undirected, json),
        Some(Commands::Git {
            path,
            limit,
            since,
            json,
        }) => commands::run_git(&path, limit, since.as_deref(), json),
        Some(Commands::Note { action }) => match action {
            NoteCommands::Add {
                target,
                body,
                kind,
                path,
            } => {
                let joined_body = body.join(" ");
                commands::run_note_add(&path, &target, &kind, &joined_body)
            }
            NoteCommands::List { target, path, json } => {
                commands::run_note_list(&path, target.as_deref(), json)
            }
            NoteCommands::Search { query, path, json } => {
                commands::run_note_search(&path, &query, json)
            }
            NoteCommands::Rm { id, path } => commands::run_note_rm(&path, id),
        },
        Some(Commands::Status { path, json }) => commands::run_status(&path, json),
        Some(Commands::Cache { action }) => match action {
            CacheCommands::List { json } => commands::run_cache_list(json),
            CacheCommands::Clean { path, all } => {
                commands::run_cache_clean(path.as_deref(), all)
            }
            CacheCommands::Rebuild { path } => commands::run_cache_rebuild(&path),
        },
    }
}

fn main() {
    logger::init_logger();

    match run() {
        Ok(output) => {
            if !output.is_empty() {
                println!("{}", output);
            }
        }
        Err(err) => {
            logger::log_error(&err);
            eprintln!("ctxmap error: {}", err);
            process::exit(1);
        }
    }
}
