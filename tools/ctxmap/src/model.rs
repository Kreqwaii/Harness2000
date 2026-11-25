use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: i64 = 1;
pub const MAX_FILE_BYTES: u64 = 1_500_000;
pub const DEFAULT_MAP_BUDGET_TOKENS: usize = 1800;
pub const DEFAULT_PACK_BUDGET_TOKENS: usize = 3000;
pub const DEFAULT_FOCUS_BUDGET_TOKENS: usize = 2200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    C,
    Cpp,
    Rust,
    JavaScript,
    TypeScript,
    Python,
    Luau,
    Go,
    CSharp,
    Java,
    Kotlin,
    Swift,
    Php,
    Dart,
    Shell,
    PowerShell,
    Sql,
    CMake,
    Toml,
    Json,
    Yaml,
    Markdown,
    Html,
    Css,
    Other,
}

impl Language {
    pub fn as_str(&self) -> &'static str {
        match self {
            Language::C => "c",
            Language::Cpp => "cpp",
            Language::Rust => "rust",
            Language::JavaScript => "js",
            Language::TypeScript => "ts",
            Language::Python => "python",
            Language::Luau => "luau",
            Language::Go => "go",
            Language::CSharp => "csharp",
            Language::Java => "java",
            Language::Kotlin => "kotlin",
            Language::Swift => "swift",
            Language::Php => "php",
            Language::Dart => "dart",
            Language::Shell => "shell",
            Language::PowerShell => "powershell",
            Language::Sql => "sql",
            Language::CMake => "cmake",
            Language::Toml => "toml",
            Language::Json => "json",
            Language::Yaml => "yaml",
            Language::Markdown => "markdown",
            Language::Html => "html",
            Language::Css => "css",
            Language::Other => "other",
        }
    }

    pub fn from_str_name(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "c" => Language::C,
            "cpp" | "c++" | "cxx" | "cc" | "hpp" => Language::Cpp,
            "rust" | "rs" => Language::Rust,
            "js" | "javascript" | "jsx" | "mjs" | "cjs" => Language::JavaScript,
            "ts" | "typescript" | "tsx" | "mts" | "cts" => Language::TypeScript,
            "py" | "python" => Language::Python,
            "lua" | "luau" => Language::Luau,
            "go" | "golang" => Language::Go,
            "cs" | "csharp" | "c#" => Language::CSharp,
            "java" => Language::Java,
            "kt" | "kotlin" => Language::Kotlin,
            "swift" => Language::Swift,
            "php" => Language::Php,
            "dart" => Language::Dart,
            "sh" | "bash" | "zsh" | "shell" => Language::Shell,
            "ps1" | "powershell" => Language::PowerShell,
            "sql" => Language::Sql,
            "cmake" => Language::CMake,
            "toml" => Language::Toml,
            "json" => Language::Json,
            "yaml" | "yml" => Language::Yaml,
            "md" | "markdown" => Language::Markdown,
            "html" | "htm" => Language::Html,
            "css" | "scss" | "less" => Language::Css,
            _ => Language::Other,
        }
    }

    pub fn is_code(&self) -> bool {
        !matches!(
            self,
            Language::Toml
                | Language::Json
                | Language::Yaml
                | Language::Markdown
                | Language::Html
                | Language::Css
                | Language::Other
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Enum,
    Interface,
    Trait,
    Impl,
    Module,
    Namespace,
    TypeAlias,
    Const,
    Macro,
    Section,
    Target,
    Table,
}

impl SymbolKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SymbolKind::Function => "fn",
            SymbolKind::Method => "method",
            SymbolKind::Class => "class",
            SymbolKind::Struct => "struct",
            SymbolKind::Enum => "enum",
            SymbolKind::Interface => "interface",
            SymbolKind::Trait => "trait",
            SymbolKind::Impl => "impl",
            SymbolKind::Module => "mod",
            SymbolKind::Namespace => "ns",
            SymbolKind::TypeAlias => "type",
            SymbolKind::Const => "const",
            SymbolKind::Macro => "macro",
            SymbolKind::Section => "section",
            SymbolKind::Target => "target",
            SymbolKind::Table => "table",
        }
    }

    pub fn from_str_name(s: &str) -> Self {
        match s {
            "fn" => SymbolKind::Function,
            "method" => SymbolKind::Method,
            "class" => SymbolKind::Class,
            "struct" => SymbolKind::Struct,
            "enum" => SymbolKind::Enum,
            "interface" => SymbolKind::Interface,
            "trait" => SymbolKind::Trait,
            "impl" => SymbolKind::Impl,
            "mod" => SymbolKind::Module,
            "ns" => SymbolKind::Namespace,
            "type" => SymbolKind::TypeAlias,
            "const" => SymbolKind::Const,
            "macro" => SymbolKind::Macro,
            "section" => SymbolKind::Section,
            "target" => SymbolKind::Target,
            "table" => SymbolKind::Table,
            _ => SymbolKind::Function,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedSymbol {
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub parent: Option<String>,
    pub signature: String,
    pub doc: Option<String>,
    pub start_line: u32,
    pub end_line: u32,
    pub is_public: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedImport {
    pub raw_target: String,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRef {
    pub from_symbol: Option<String>,
    pub target_name: String,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParseOutput {
    pub language: Language,
    pub line_count: u32,
    pub module_doc: Option<String>,
    pub symbols: Vec<ParsedSymbol>,
    pub imports: Vec<ParsedImport>,
    pub refs: Vec<ParsedRef>,
    pub is_entry_point: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub language: Language,
    pub size_bytes: u64,
    pub mtime_secs: i64,
    pub hash: String,
    pub line_count: u32,
    pub module_doc: Option<String>,
    pub is_entry_point: bool,
    pub rank: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolRecord {
    pub id: i64,
    pub file_id: i64,
    pub file_path: String,
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub parent: Option<String>,
    pub signature: String,
    pub doc: Option<String>,
    pub start_line: u32,
    pub end_line: u32,
    pub is_public: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRecord {
    pub from_file_id: i64,
    pub from_path: String,
    pub raw_target: String,
    pub resolved_file_id: Option<i64>,
    pub resolved_path: Option<String>,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteRecord {
    pub id: i64,
    pub target: String,
    pub kind: String,
    pub body: String,
    pub created_at: String,
    pub stale: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncStats {
    pub total_files: usize,
    pub added: usize,
    pub modified: usize,
    pub removed: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub duration_ms: u64,
}

pub fn estimate_tokens(text: &str) -> usize {
    // Fast conservative BPE approximation (~3.6 chars/token on mixed code/prose).
    (text.len() + 3) / 4 + text.lines().count() / 6
}
