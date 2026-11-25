use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use ctxmap::commands;
use ctxmap::db::CacheDb;
use ctxmap::git_info;
use ctxmap::graph;
use ctxmap::logger;
use ctxmap::model::{estimate_tokens, Language, SymbolKind};
use ctxmap::query::{self, PackOptions};
use ctxmap::scanner;

macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => {
        if !($cond) {
            return Err(format!($($arg)*));
        }
    };
}

struct TestLogger {
    file: File,
}

impl TestLogger {
    fn new(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create log parent dir {}: {e}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
        Ok(Self { file })
    }

    fn log(&mut self, msg: &str) {
        println!("{msg}");
        let _ = writeln!(self.file, "{msg}");
        let _ = self.file.flush();
    }
}

struct StressWorkspace {
    root: PathBuf,
    cache_home: PathBuf,
    repos_dir: PathBuf,
}

impl StressWorkspace {
    fn new() -> Result<Self, String> {
        let base = std::env::temp_dir()
            .join("h2k_tmp")
            .join(format!("ctxmap_stress_{}", std::process::id()));
        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        let cache_home = base.join("cache_home");
        let repos_dir = base.join("repos");
        fs::create_dir_all(&cache_home)
            .map_err(|e| format!("create_dir_all cache_home failed: {e}"))?;
        fs::create_dir_all(&repos_dir)
            .map_err(|e| format!("create_dir_all repos_dir failed: {e}"))?;
        Ok(Self {
            root: base,
            cache_home,
            repos_dir,
        })
    }

    fn make_repo(&self, name: &str) -> Result<PathBuf, String> {
        let dir = self.repos_dir.join(name);
        if dir.exists() {
            fs::remove_dir_all(&dir)
                .map_err(|e| format!("failed cleaning repo {}: {e}", dir.display()))?;
        }
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed creating repo {}: {e}", dir.display()))?;
        Ok(dir)
    }

    fn cleanup(&self) -> Result<(), String> {
        if self.root.exists() {
            fs::remove_dir_all(&self.root).map_err(|e| {
                format!(
                    "failed to remove stress workspace {}: {e}",
                    self.root.display()
                )
            })?;
        }
        Ok(())
    }
}

impl Drop for StressWorkspace {
    fn drop(&mut self) {
        if self.root.exists() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn write_file(repo: &Path, rel: &str, content: &str) -> Result<(), String> {
    let full = repo.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {} failed: {e}", parent.display()))?;
    }
    fs::write(&full, content.as_bytes())
        .map_err(|e| format!("write {} failed: {e}", full.display()))
}

fn write_bytes(repo: &Path, rel: &str, content: &[u8]) -> Result<(), String> {
    let full = repo.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {} failed: {e}", parent.display()))?;
    }
    fs::write(&full, content).map_err(|e| format!("write_bytes {} failed: {e}", full.display()))
}

fn run_git_cmd(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("failed to spawn git {:?}: {e}", args))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "git {:?} failed (code={:?}): stdout=`{}` stderr=`{}`",
            args,
            output.status.code(),
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn walk_non_git_entries(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("read_dir {} failed: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == ".git") {
            continue;
        }
        out.push(path.clone());
        if path.is_dir() {
            walk_non_git_entries(&path, out)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Test 1: Multi-Language Parsers & Anti-Pollution Checks
// ---------------------------------------------------------------------------
fn test_multilang_parsers(ws: &StressWorkspace) -> Result<String, String> {
    let repo = ws.make_repo("polyglot")?;

    write_file(
        &repo,
        "Cargo.toml",
        r#"[package]
name = "polyglot_pkg"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "poly_cli"
path = "src/lib.rs"

[dependencies]
serde = "1.0"
# fake_dep = "9.9.9"
"#,
    )?;

    write_file(
        &repo,
        "package.json",
        r#"{
  "name": "poly-web",
  "version": "1.0.0",
  "scripts": {
    "build": "tsc -b",
    "test": "vitest run"
  },
  "dependencies": {
    "zod": "^3.23.0"
  }
}
"#,
    )?;

    write_file(
        &repo,
        "CMakeLists.txt",
        r#"cmake_minimum_required(VERSION 3.20)
project(CtxStressCpp LANGUAGES CXX)
find_package(Threads REQUIRED)
add_library(engine_lib cpp/engine.cpp)
add_executable(engine_app cpp/engine.cpp)
function(ctx_cmake_helper arg)
    message(STATUS "${arg}")
endfunction()
# add_executable(fake_cmake_target main.cpp)
# find_package(FakePkg REQUIRED)
"#,
    )?;

    write_file(
        &repo,
        "README.md",
        r#"# Polyglot Architecture

## Overview
System overview documentation.

```markdown
# FakeFenceHeading
## FakeSubHeading
```

## Details
Detailed subsystem notes.
"#,
    )?;

    write_file(
        &repo,
        "cpp/engine.hpp",
        r#"#pragma once
#include <string>

namespace Engine {
    struct Config {
        int threads;
    };

    enum class Mode {
        Fast,
        Safe
    };

    class CoreEngine {
    public:
        explicit CoreEngine(const Config& cfg);
        int compute(int x);
    };
}
// void fake_cpp_comment_fn(int a);
/* class FakeCppBlockClass {}; #include "fake_header.hpp" */
"#,
    )?;

    write_file(
        &repo,
        "cpp/engine.cpp",
        r#"#include "engine.hpp"
#define ENGINE_SCALE 4

using ScoreAlias = int;

namespace Engine {
    CoreEngine::CoreEngine(const Config& cfg) {}

    int CoreEngine::compute(int x) {
        const char* fake_s = "int fake_cpp_string_fn() { return 0; } #include \"fake.h\"";
        const char* raw_s = R"(void fake_cpp_raw_fn() {})";
        // #include "fake_comment.h"
        (void)fake_s;
        (void)raw_s;
        return x * ENGINE_SCALE;
    }
}
"#,
    )?;

    write_file(
        &repo,
        "src/helpers.rs",
        r#"pub fn helper_magic(seed: u32) -> u32 {
    seed + 7
}
"#,
    )?;

    write_file(
        &repo,
        "src/lib.rs",
        r#"use std::collections::HashMap;
pub mod helpers;

pub mod inline_mod {
    pub const INLINE_FLAG: u8 = 1;
}

pub type ByteCount = usize;
pub const MAX_RETRIES: usize = 3;

pub struct PacketBuilder {
    pub size: ByteCount,
}

pub enum PacketKind {
    Ping,
    Data,
}

pub trait EncodePacket {
    fn encode(&self) -> Vec<u8>;
}

impl EncodePacket for PacketBuilder {
    fn encode(&self) -> Vec<u8> {
        vec![1, 2]
    }
}

macro_rules! make_tag {
    ($x:expr) => {
        $x
    };
}

pub fn build_packet(builder: &PacketBuilder) -> u32 {
    // fn fake() {}
    // pub fn fake_rust_comment() {}
    /* struct FakeRustBlock; use fake::mod::Thing; */
    let fake_lit = "fn fake_s() {} pub fn fake_rust_string() {} use fake::str::Mod;";
    let _ = fake_lit;
    let _map: HashMap<&str, usize> = HashMap::new();
    helpers::helper_magic(builder.size as u32)
}
"#,
    )?;

    write_file(
        &repo,
        "web/utils.ts",
        r#"export function formatScore(n: number): string {
    return String(n);
}
"#,
    )?;

    write_file(
        &repo,
        "web/app.ts",
        r#"import { formatScore } from "./utils";

export interface AppState {
    ready: boolean;
}

export type UserId = string;

export enum Role {
    Admin = "admin",
    Guest = "guest",
}

export class AppController {
    run(val: number): string {
        return formatScore(val);
    }
}

export const DEFAULT_TIMEOUT = 5000;

export const bootstrapApp = (id: UserId): void => {
    // export function fakeTsComment() {}
    /* import { fake } from "./fake_ts"; class FakeTsBlock {} */
    const fakeCode = "export function fakeTsString() {} import { x } from './fake_str_ts';";
    const fakeTmpl = `export class FakeTsTemplate {}`;
    console.log(id, fakeCode, fakeTmpl);
};
"#,
    )?;

    write_file(
        &repo,
        "py/models.py",
        r#"class TaskItem:
    def __init__(self, name: str) -> None:
        self.name = name
"#,
    )?;

    write_file(
        &repo,
        "py/worker.py",
        r#"import json
from .models import TaskItem

MAX_JOBS = 16

class JobRunner:
    def start(self, item: TaskItem) -> int:
        return len(item.name)

def run_batch(count: int) -> int:
    # def fake_py_comment(): pass
    # import fake_py_mod
    doc_fake = """
class FakePyDocstring:
    pass
def fake_py_doc_fn():
    pass
"""
    msg = "def fake_py_string(): pass"
    t = TaskItem("batch")
    return count + MAX_JOBS + len(doc_fake) + len(msg) + len(json.dumps(t.name))
"#,
    )?;

    write_file(
        &repo,
        "luau/net.luau",
        r#"local Net = {}

function Net.send(payload: string): boolean
    return #payload > 0
end

return Net
"#,
    )?;

    write_file(
        &repo,
        "luau/game.luau",
        r#"local Net = require("./net")

export type PlayerData = {
    score: number,
}

local Game = {}

function Game:Init(data: PlayerData)
    return data.score
end

local function calcBonus(v: number): number
    return v * 2
end

Game.Tick = function(dt: number)
    -- function fakeLuauComment() end
    --[[ local fake = require("./fake_luau") function Game:FakeBlock() end ]]
    local txt = "local function fakeLuauString() end require('./fake_luau_str')"
    if dt > 0 and #txt > 0 then
        return Net.send("ping")
    end
    return false
end

return Game
"#,
    )?;

    write_file(
        &repo,
        "go/server.go",
        r#"package server

import (
    "fmt"
)

type ServerConfig struct {
    Port int
}

type Handler interface {
    Serve()
}

func (c *ServerConfig) Start() string {
    // func FakeGoComment() {}
    const fake = "func FakeGoString() {}"
    return fmt.Sprint(c.Port, fake)
}

func NewServer(port int) *ServerConfig {
    return &ServerConfig{Port: port}
}
"#,
    )?;

    write_file(
        &repo,
        "cs/Service.cs",
        r#"using System;

namespace App.Core {
    public interface IWorker {
        void Execute();
    }

    public class SyncService : IWorker {
        // public class FakeCsComment {}
        public void Execute() {
            var s = "public void FakeCsString() {}";
            Console.WriteLine(s);
        }
    }
}
"#,
    )?;

    write_file(
        &repo,
        "java/Broker.java",
        r#"package com.ctxmap.test;

import java.util.List;

public enum Status {
    OK,
    ERR
}

public class Broker {
    // public class FakeJavaComment {}
    public int dispatch(List<String> items) {
        String s = "public void fakeJavaString() {}";
        return items.size() + s.length();
    }
}
"#,
    )?;

    write_file(
        &repo,
        "sql/schema.sql",
        r#"CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    email TEXT NOT NULL
);

CREATE VIEW active_users AS
SELECT id, email FROM users;

CREATE INDEX idx_users_email ON users(email);

-- CREATE TABLE fake_sql_comment (id INT);
/* CREATE VIEW fake_sql_view AS SELECT 1; */
"#,
    )?;

    let mut db = CacheDb::open(&repo)?;
    let sync = scanner::sync_repo(&mut db, false)?;
    graph::rebuild_graph_metrics(&mut db)?;

    let files = db.list_files()?;
    let symbols = db.list_symbols()?;
    let imports = db.list_imports()?;
    let refs = db.list_all_refs()?;

    ensure!(
        sync.total_files == files.len(),
        "sync.total_files ({}) != files.len() ({})",
        sync.total_files,
        files.len()
    );

    let detected_langs: HashSet<Language> = files.iter().map(|f| f.language).collect();
    let expected_langs = [
        Language::Cpp,
        Language::Rust,
        Language::TypeScript,
        Language::Python,
        Language::Luau,
        Language::Go,
        Language::CSharp,
        Language::Java,
        Language::Sql,
        Language::CMake,
        Language::Toml,
        Language::Json,
        Language::Markdown,
    ];
    for lang in expected_langs {
        ensure!(
            detected_langs.contains(&lang),
            "missing detected language {:?}; got {:?}",
            lang,
            detected_langs
        );
    }

    for sym in &symbols {
        ensure!(
            sym.start_line >= 1 && sym.end_line >= sym.start_line,
            "invalid line span for symbol `{}` in `{}`: {}-{}",
            sym.qualified_name,
            sym.file_path,
            sym.start_line,
            sym.end_line
        );
    }

    let has_sym = |file_suffix: &str, name: &str, kind: Option<SymbolKind>| -> bool {
        symbols.iter().any(|s| {
            s.file_path.ends_with(file_suffix)
                && (s.name == name || s.qualified_name == name)
                && kind.map_or(true, |k| s.kind == k)
        })
    };

    // C++
    ensure!(has_sym("cpp/engine.hpp", "Engine", Some(SymbolKind::Namespace)), "missing C++ namespace Engine");
    ensure!(has_sym("cpp/engine.hpp", "Config", Some(SymbolKind::Struct)), "missing C++ struct Config");
    ensure!(has_sym("cpp/engine.hpp", "Mode", Some(SymbolKind::Enum)), "missing C++ enum Mode");
    ensure!(has_sym("cpp/engine.hpp", "CoreEngine", Some(SymbolKind::Class)), "missing C++ class CoreEngine");
    ensure!(has_sym("cpp/engine.cpp", "ENGINE_SCALE", Some(SymbolKind::Macro)), "missing C++ macro ENGINE_SCALE");
    ensure!(has_sym("cpp/engine.cpp", "ScoreAlias", Some(SymbolKind::TypeAlias)), "missing C++ alias ScoreAlias");
    ensure!(
        symbols.iter().any(|s| s.file_path.ends_with("cpp/engine.cpp") && s.name == "compute"),
        "missing C++ method CoreEngine::compute"
    );

    // Rust
    ensure!(has_sym("src/lib.rs", "inline_mod", Some(SymbolKind::Module)), "missing Rust inline module inline_mod");
    ensure!(has_sym("src/lib.rs", "ByteCount", Some(SymbolKind::TypeAlias)), "missing Rust type ByteCount");
    ensure!(has_sym("src/lib.rs", "MAX_RETRIES", Some(SymbolKind::Const)), "missing Rust const MAX_RETRIES");
    ensure!(has_sym("src/lib.rs", "PacketBuilder", Some(SymbolKind::Struct)), "missing Rust struct PacketBuilder");
    ensure!(has_sym("src/lib.rs", "PacketKind", Some(SymbolKind::Enum)), "missing Rust enum PacketKind");
    ensure!(has_sym("src/lib.rs", "EncodePacket", Some(SymbolKind::Trait)), "missing Rust trait EncodePacket");
    ensure!(has_sym("src/lib.rs", "make_tag", Some(SymbolKind::Macro)), "missing Rust macro make_tag");
    ensure!(has_sym("src/lib.rs", "build_packet", Some(SymbolKind::Function)), "missing Rust fn build_packet");

    // TypeScript
    ensure!(has_sym("web/app.ts", "AppState", Some(SymbolKind::Interface)), "missing TS interface AppState");
    ensure!(has_sym("web/app.ts", "UserId", Some(SymbolKind::TypeAlias)), "missing TS type UserId");
    ensure!(has_sym("web/app.ts", "Role", Some(SymbolKind::Enum)), "missing TS enum Role");
    ensure!(has_sym("web/app.ts", "AppController", Some(SymbolKind::Class)), "missing TS class AppController");
    ensure!(has_sym("web/app.ts", "run", Some(SymbolKind::Method)), "missing TS method AppController.run");
    ensure!(has_sym("web/app.ts", "DEFAULT_TIMEOUT", Some(SymbolKind::Const)), "missing TS const DEFAULT_TIMEOUT");
    ensure!(has_sym("web/app.ts", "bootstrapApp", Some(SymbolKind::Function)), "missing TS arrow fn bootstrapApp");

    // Python
    ensure!(has_sym("py/worker.py", "MAX_JOBS", Some(SymbolKind::Const)), "missing Python const MAX_JOBS");
    ensure!(has_sym("py/worker.py", "JobRunner", Some(SymbolKind::Class)), "missing Python class JobRunner");
    ensure!(has_sym("py/worker.py", "start", Some(SymbolKind::Method)), "missing Python method JobRunner.start");
    ensure!(has_sym("py/worker.py", "run_batch", Some(SymbolKind::Function)), "missing Python fn run_batch");

    // Luau
    ensure!(has_sym("luau/game.luau", "PlayerData", Some(SymbolKind::TypeAlias)), "missing Luau export type PlayerData");
    ensure!(has_sym("luau/game.luau", "Game", Some(SymbolKind::Module)), "missing Luau module Game");
    ensure!(has_sym("luau/game.luau", "Init", Some(SymbolKind::Method)), "missing Luau method Game:Init");
    ensure!(has_sym("luau/game.luau", "calcBonus", Some(SymbolKind::Function)), "missing Luau fn calcBonus");
    ensure!(has_sym("luau/game.luau", "Tick", Some(SymbolKind::Method)), "missing Luau method Game.Tick");

    // Go
    ensure!(has_sym("go/server.go", "ServerConfig", Some(SymbolKind::Struct)), "missing Go struct ServerConfig");
    ensure!(has_sym("go/server.go", "Handler", Some(SymbolKind::Interface)), "missing Go interface Handler");
    ensure!(has_sym("go/server.go", "Start", Some(SymbolKind::Method)), "missing Go method Start");
    ensure!(has_sym("go/server.go", "NewServer", Some(SymbolKind::Function)), "missing Go fn NewServer");

    // C# & Java
    ensure!(has_sym("cs/Service.cs", "IWorker", Some(SymbolKind::Interface)), "missing C# interface IWorker");
    ensure!(has_sym("cs/Service.cs", "SyncService", Some(SymbolKind::Class)), "missing C# class SyncService");
    ensure!(has_sym("cs/Service.cs", "Execute", Some(SymbolKind::Method)), "missing C# method Execute");
    ensure!(has_sym("java/Broker.java", "Status", Some(SymbolKind::Enum)), "missing Java enum Status");
    ensure!(has_sym("java/Broker.java", "Broker", Some(SymbolKind::Class)), "missing Java class Broker");
    ensure!(has_sym("java/Broker.java", "dispatch", Some(SymbolKind::Method)), "missing Java method dispatch");

    // SQL, CMake, Cargo.toml, package.json, Markdown
    ensure!(has_sym("sql/schema.sql", "users", Some(SymbolKind::Table)), "missing SQL table users");
    ensure!(has_sym("sql/schema.sql", "active_users", Some(SymbolKind::Table)), "missing SQL view active_users");
    ensure!(has_sym("sql/schema.sql", "idx_users_email", Some(SymbolKind::Table)), "missing SQL index idx_users_email");
    ensure!(has_sym("CMakeLists.txt", "CtxStressCpp", Some(SymbolKind::Target)), "missing CMake project target");
    ensure!(has_sym("CMakeLists.txt", "engine_lib", Some(SymbolKind::Target)), "missing CMake library target");
    ensure!(has_sym("CMakeLists.txt", "engine_app", Some(SymbolKind::Target)), "missing CMake executable target");
    ensure!(has_sym("CMakeLists.txt", "ctx_cmake_helper", Some(SymbolKind::Function)), "missing CMake function");
    ensure!(has_sym("Cargo.toml", "package::polyglot_pkg", Some(SymbolKind::Target)), "missing Cargo package target");
    ensure!(has_sym("Cargo.toml", "bin::poly_cli", Some(SymbolKind::Target)), "missing Cargo bin target");
    ensure!(has_sym("package.json", "scripts::build", Some(SymbolKind::Target)), "missing npm build script target");
    ensure!(has_sym("package.json", "scripts::test", Some(SymbolKind::Target)), "missing npm test script target");
    ensure!(has_sym("README.md", "Polyglot Architecture", Some(SymbolKind::Section)), "missing MD H1 section");
    ensure!(has_sym("README.md", "Overview", Some(SymbolKind::Section)), "missing MD H2 Overview");
    ensure!(has_sym("README.md", "Details", Some(SymbolKind::Section)), "missing MD H2 Details");

    // Imports
    let has_imp = |file_suffix: &str, raw: &str| -> bool {
        imports
            .iter()
            .any(|i| i.from_path.ends_with(file_suffix) && i.raw_target.contains(raw))
    };
    ensure!(has_imp("cpp/engine.cpp", "engine.hpp"), "missing C++ #include engine.hpp");
    ensure!(has_imp("src/lib.rs", "HashMap"), "missing Rust use HashMap");
    ensure!(has_imp("src/lib.rs", "helpers"), "missing Rust mod helpers");
    ensure!(has_imp("web/app.ts", "./utils"), "missing TS import ./utils");
    ensure!(has_imp("py/worker.py", "json"), "missing Python import json");
    ensure!(has_imp("py/worker.py", ".models"), "missing Python import .models");
    ensure!(has_imp("luau/game.luau", "./net"), "missing Luau require ./net");
    ensure!(has_imp("go/server.go", "fmt"), "missing Go import fmt");
    ensure!(has_imp("cs/Service.cs", "System"), "missing C# using System");
    ensure!(has_imp("java/Broker.java", "java.util.List"), "missing Java import List");
    ensure!(has_imp("CMakeLists.txt", "Threads"), "missing CMake find_package Threads");
    ensure!(has_imp("Cargo.toml", "serde"), "missing Cargo dep serde");
    ensure!(has_imp("package.json", "zod"), "missing package.json dep zod");

    // Cross-file refs
    ensure!(
        refs.iter().any(|r| r.from_path.ends_with("src/lib.rs") && r.target_name == "helper_magic"),
        "missing cross-file Rust ref helper_magic"
    );
    ensure!(
        refs.iter().any(|r| r.from_path.ends_with("web/app.ts") && r.target_name == "formatScore"),
        "missing cross-file TS ref formatScore"
    );
    ensure!(
        refs.iter().any(|r| r.from_path.ends_with("py/worker.py") && r.target_name == "TaskItem"),
        "missing cross-file Python ref TaskItem"
    );
    ensure!(
        refs.iter().any(|r| r.from_path.ends_with("luau/game.luau") && r.target_name == "send"),
        "missing cross-file Luau ref Net.send"
    );

    // Visibility checks (exported/pub vs private)
    ensure!(
        symbols.iter().any(|s| s.file_path.ends_with("web/app.ts") && s.name == "AppController" && s.is_public),
        "expected exported TS AppController to have is_public=true"
    );
    ensure!(
        symbols.iter().any(|s| s.file_path.ends_with("luau/game.luau") && s.name == "PlayerData" && s.is_public),
        "expected Luau export type PlayerData to have is_public=true"
    );
    ensure!(
        symbols.iter().any(|s| s.file_path.ends_with("luau/game.luau") && s.name == "calcBonus" && !s.is_public),
        "expected Luau local function calcBonus to have is_public=false"
    );

    // Anti-pollution checks
    let forbidden_names = [
        "fake",
        "fake_s",
        "fake_cpp_comment_fn",
        "FakeCppBlockClass",
        "fake_cpp_string_fn",
        "fake_cpp_raw_fn",
        "fake_rust_comment",
        "FakeRustBlock",
        "fake_rust_string",
        "fakeTsComment",
        "FakeTsBlock",
        "fakeTsString",
        "FakeTsTemplate",
        "fake_py_comment",
        "FakePyDocstring",
        "fake_py_doc_fn",
        "fake_py_string",
        "fakeLuauComment",
        "FakeBlock",
        "fakeLuauString",
        "FakeGoComment",
        "FakeGoString",
        "FakeCsComment",
        "FakeCsString",
        "FakeJavaComment",
        "fakeJavaString",
        "fake_sql_comment",
        "fake_sql_view",
        "fake_cmake_target",
        "FakeFenceHeading",
        "FakeSubHeading",
    ];
    for sym in &symbols {
        for bad in forbidden_names {
            ensure!(
                sym.name != bad && !sym.qualified_name.contains(bad),
                "polluted symbol `{}` ({}) leaked from comment/string/fence in `{}`",
                sym.qualified_name,
                bad,
                sym.file_path
            );
        }
    }

    let forbidden_imports = [
        "fake.h",
        "fake_comment.h",
        "fake_header.hpp",
        "fake_str.hpp",
        "fake::mod::Thing",
        "fake::str::Mod",
        "fake_ts",
        "fake_str_ts",
        "fake_py_mod",
        "fake_luau",
        "fake_luau_str",
        "FakePkg",
        "fake_dep",
    ];
    for imp in &imports {
        for bad in forbidden_imports {
            ensure!(
                !imp.raw_target.contains(bad),
                "polluted import `{}` ({}) leaked from comment/string in `{}`",
                imp.raw_target,
                bad,
                imp.from_path
            );
        }
    }

    Ok(format!(
        "files={}, langs={}, symbols={}, imports={}, refs={}, 0 fake leaks",
        files.len(),
        detected_langs.len(),
        symbols.len(),
        imports.len(),
        refs.len()
    ))
}

// ---------------------------------------------------------------------------
// Test 2: Incremental Sync, Filtering & Repo Isolation
// ---------------------------------------------------------------------------
fn test_incremental_sync_and_isolation(ws: &StressWorkspace) -> Result<String, String> {
    let repo = ws.make_repo("sync_iso")?;

    // Initialize `.git` so `ignore` crate evaluates `.gitignore` rules cleanly alongside noise dirs.
    run_git_cmd(&repo, &["init", "-q"])?;

    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"sync_iso\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write_file(
        &repo,
        ".gitignore",
        "ignored_custom/\n*.generated.ts\n",
    )?;
    write_file(
        &repo,
        "src/alpha.rs",
        "pub fn alpha_fn() -> i32 {\n    10\n}\n",
    )?;
    write_file(
        &repo,
        "src/beta.rs",
        "pub fn beta_fn_unique() -> i32 {\n    20\n}\n",
    )?;
    write_file(&repo, "Cargo.lock", "# lockfile\nversion = 3\n")?;
    write_file(&repo, "package-lock.json", "{\"name\":\"lock\"}\n")?;
    write_file(&repo, "node_modules/pkg/index.js", "export function nmSkip() {}\n")?;
    write_file(&repo, "target/debug/out.rs", "pub fn target_skip() {}\n")?;
    write_file(&repo, "ignored_custom/secret.ts", "export function gitignoredDirSkip() {}\n")?;
    write_file(&repo, "src/schema.generated.ts", "export function gitignoredGlobSkip() {}\n")?;
    write_bytes(
        &repo,
        "src/binary_blob.rs",
        b"pub fn binary_should_skip() {}\x00\x00\x01\x02BINARY",
    )?;

    let mut entries_before = Vec::new();
    walk_non_git_entries(&repo, &mut entries_before)?;
    let before_count = entries_before.len();

    let mut db = CacheDb::open(&repo)?;
    let sync1 = scanner::sync_repo(&mut db, false)?;
    graph::rebuild_graph_metrics(&mut db)?;

    // Verify 0 artifacts created inside target repo directory.
    let mut entries_after = Vec::new();
    walk_non_git_entries(&repo, &mut entries_after)?;
    ensure!(
        entries_after.len() == before_count,
        "target repo modified during indexing: before={}, after={}",
        before_count,
        entries_after.len()
    );
    for p in &entries_after {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        ensure!(
            !name.ends_with(".db")
                && !name.ends_with(".db-wal")
                && !name.ends_with(".db-shm")
                && name != "applogs.txt"
                && !name.starts_with(".ctxmap"),
            "unexpected ctxmap artifact inside target repo: {}",
            p.display()
        );
    }

    // Verify skipped files absent from DB.
    for skipped_rel in [
        "Cargo.lock",
        "package-lock.json",
        "node_modules/pkg/index.js",
        "target/debug/out.rs",
        "ignored_custom/secret.ts",
        "src/schema.generated.ts",
        "src/binary_blob.rs",
    ] {
        ensure!(
            db.get_file_by_path(skipped_rel)?.is_none(),
            "skipped/binary/gitignored file `{}` was wrongly indexed",
            skipped_rel
        );
    }
    ensure!(db.get_file_by_path("src/alpha.rs")?.is_some(), "src/alpha.rs missing");
    ensure!(db.get_file_by_path("src/beta.rs")?.is_some(), "src/beta.rs missing");

    let old_alpha_syms = db.find_symbols_by_name("alpha_fn")?;
    ensure!(old_alpha_syms.len() == 1, "expected 1 alpha_fn symbol");
    let old_alpha_end = old_alpha_syms[0].end_line;

    // Warm sync with no edits -> 0 changes.
    let sync2 = scanner::sync_repo(&mut db, false)?;
    ensure!(
        sync2.added == 0 && sync2.modified == 0 && sync2.removed == 0,
        "expected 0 changes on no-op sync2, got +{}/~{}/-{}",
        sync2.added,
        sync2.modified,
        sync2.removed
    );
    ensure!(
        sync2.unchanged == sync1.total_files,
        "expected unchanged ({}) == total_files ({})",
        sync2.unchanged,
        sync1.total_files
    );

    // Mutate: modify 1 file (changing byte size and span), add 1 file, delete 1 file.
    write_file(
        &repo,
        "src/alpha.rs",
        "pub fn alpha_fn() -> i32 {\n    let a = 10;\n    let b = 20;\n    let c = 30;\n    let d = 40;\n    a + b + c + d\n}\n",
    )?;
    write_file(
        &repo,
        "src/gamma.rs",
        "pub fn gamma_unique_fts() -> i32 {\n    30\n}\n",
    )?;
    fs::remove_file(repo.join("src/beta.rs"))
        .map_err(|e| format!("failed removing src/beta.rs: {e}"))?;

    let sync3 = scanner::sync_repo(&mut db, false)?;
    graph::rebuild_graph_metrics(&mut db)?;
    ensure!(
        sync3.added == 1 && sync3.modified == 1 && sync3.removed == 1,
        "expected +1 ~1 -1, got +{} ~{} -{}",
        sync3.added,
        sync3.modified,
        sync3.removed
    );

    // Deleted file & symbols removed from DB and FTS5.
    ensure!(
        db.get_file_by_path("src/beta.rs")?.is_none(),
        "deleted src/beta.rs still in DB"
    );
    let fts_sym_deleted = db.search_fts_symbols("beta_fn_unique", 10)?;
    ensure!(
        fts_sym_deleted.is_empty(),
        "deleted symbol beta_fn_unique still present in FTS5"
    );
    let fts_file_deleted = db.search_fts_files("beta_fn_unique", 10)?;
    ensure!(
        fts_file_deleted.is_empty(),
        "deleted file beta.rs still present in fts_files"
    );

    // Modified symbol span updated.
    let new_alpha_syms = db.find_symbols_by_name("alpha_fn")?;
    ensure!(new_alpha_syms.len() == 1, "expected 1 updated alpha_fn");
    ensure!(
        new_alpha_syms[0].end_line > old_alpha_end,
        "expected alpha_fn end_line to grow from {} to > {}, got {}",
        old_alpha_end,
        old_alpha_end,
        new_alpha_syms[0].end_line
    );

    // Added file searchable in FTS5.
    let fts_gamma = db.search_fts_symbols("gamma_unique_fts", 10)?;
    ensure!(
        !fts_gamma.is_empty(),
        "newly added gamma_unique_fts missing from FTS5"
    );

    Ok(format!(
        "sync1={} files, sync2=+0~0-0 ({}ms), sync3=+{}~{}-{}, alpha end_line {}->{}",
        sync1.total_files,
        sync2.duration_ms,
        sync3.added,
        sync3.modified,
        sync3.removed,
        old_alpha_end,
        new_alpha_syms[0].end_line
    ))
}

// ---------------------------------------------------------------------------
// Test 3: Graph Resolution, PageRank, Impact & Trace
// ---------------------------------------------------------------------------
fn test_graph_pagerank_impact_trace(ws: &StressWorkspace) -> Result<String, String> {
    let repo = ws.make_repo("graph_repo")?;

    write_file(
        &repo,
        "package.json",
        "{\"name\":\"graph-repo\",\"version\":\"0.1.0\"}\n",
    )?;
    write_file(
        &repo,
        "src/core.ts",
        r#"export interface CoreRecord {
    id: string;
}

export function coreHash(input: string): string {
    return input.trim();
}
"#,
    )?;
    write_file(
        &repo,
        "src/repo.ts",
        r#"import { coreHash, CoreRecord } from "./core";

export function loadRecord(id: string): CoreRecord {
    return { id: coreHash(id) };
}
"#,
    )?;
    write_file(
        &repo,
        "src/service.ts",
        r#"import { loadRecord } from "./repo";

export function handleRequest(id: string): string {
    return loadRecord(id).id;
}
"#,
    )?;
    write_file(
        &repo,
        "src/entry.ts",
        r#"import { handleRequest } from "./service";

export function bootApp(): string {
    return handleRequest("u1");
}
"#,
    )?;
    write_file(
        &repo,
        "tests/core.spec.ts",
        r#"import { coreHash } from "../src/core";

export function testCoreHash(): boolean {
    return coreHash("a") === "a";
}
"#,
    )?;

    // Rust chain: rust_pkg/src/main.rs -> rust_pkg/src/api.rs -> rust_pkg/src/db.rs
    write_file(
        &repo,
        "rust_pkg/Cargo.toml",
        "[package]\nname = \"rust_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write_file(
        &repo,
        "rust_pkg/src/db.rs",
        "pub fn query_user_row(id: i64) -> i64 {\n    id * 2\n}\n",
    )?;
    write_file(
        &repo,
        "rust_pkg/src/api.rs",
        "use crate::db::query_user_row;\n\npub fn fetch_user_dto(id: i64) -> i64 {\n    query_user_row(id)\n}\n",
    )?;
    write_file(
        &repo,
        "rust_pkg/src/lib.rs",
        "pub mod api;\npub mod db;\n",
    )?;
    write_file(
        &repo,
        "rust_pkg/src/main.rs",
        "mod api;\n\nfn main() {\n    let _ = api::fetch_user_dto(42);\n}\n",
    )?;

    let mut db = CacheDb::open(&repo)?;
    let _ = scanner::sync_repo(&mut db, false)?;
    graph::rebuild_graph_metrics(&mut db)?;

    let core_f = db
        .get_file_by_path("src/core.ts")?
        .ok_or("missing src/core.ts")?;
    let repo_f = db
        .get_file_by_path("src/repo.ts")?
        .ok_or("missing src/repo.ts")?;
    let service_f = db
        .get_file_by_path("src/service.ts")?
        .ok_or("missing src/service.ts")?;
    let entry_f = db
        .get_file_by_path("src/entry.ts")?
        .ok_or("missing src/entry.ts")?;
    let spec_f = db
        .get_file_by_path("tests/core.spec.ts")?
        .ok_or("missing tests/core.spec.ts")?;

    let main_rs = db
        .get_file_by_path("rust_pkg/src/main.rs")?
        .ok_or("missing rust_pkg/src/main.rs")?;
    let api_rs = db
        .get_file_by_path("rust_pkg/src/api.rs")?
        .ok_or("missing rust_pkg/src/api.rs")?;
    let db_rs = db
        .get_file_by_path("rust_pkg/src/db.rs")?
        .ok_or("missing rust_pkg/src/db.rs")?;

    // Check resolved_file_id populated on imports.
    let assert_imp_resolved = |from_id: i64, to_id: i64, label: &str| -> Result<(), String> {
        let imps = db.list_imports_from_file(from_id)?;
        ensure!(
            imps.iter().any(|i| i.resolved_file_id == Some(to_id)),
            "import edge {} not resolved (got {:?})",
            label,
            imps
        );
        Ok(())
    };
    assert_imp_resolved(entry_f.id, service_f.id, "entry.ts -> service.ts")?;
    assert_imp_resolved(service_f.id, repo_f.id, "service.ts -> repo.ts")?;
    assert_imp_resolved(repo_f.id, core_f.id, "repo.ts -> core.ts")?;
    assert_imp_resolved(spec_f.id, core_f.id, "core.spec.ts -> core.ts")?;
    assert_imp_resolved(main_rs.id, api_rs.id, "main.rs -> api.rs")?;
    assert_imp_resolved(api_rs.id, db_rs.id, "api.rs -> db.rs")?;

    // PageRank invariants.
    ensure!(
        core_f.rank > entry_f.rank,
        "expected core.ts rank ({:.4}) > entry.ts rank ({:.4})",
        core_f.rank,
        entry_f.rank
    );
    ensure!(
        db_rs.rank > main_rs.rank,
        "expected db.rs rank ({:.4}) > main.rs rank ({:.4})",
        db_rs.rank,
        main_rs.rank
    );

    // Impact on core.ts.
    let impact = graph::compute_impact(&db, "core.ts", 4)?;
    ensure!(impact.root_file == "src/core.ts", "wrong impact root_file: {}", impact.root_file);
    let has_hop = |path: &str, depth: usize, expect_test: Option<bool>| -> bool {
        impact.nodes.iter().any(|n| {
            n.file_path == path
                && n.depth == depth
                && expect_test.map_or(true, |t| n.is_test == t)
        })
    };
    ensure!(has_hop("src/repo.ts", 1, Some(false)), "missing hop-1 src/repo.ts in impact");
    ensure!(has_hop("tests/core.spec.ts", 1, Some(true)), "missing hop-1 test tests/core.spec.ts with is_test=true");
    ensure!(has_hop("src/service.ts", 2, None), "missing hop-2 src/service.ts in impact");
    ensure!(has_hop("src/entry.ts", 3, None), "missing hop-3 src/entry.ts in impact");

    // Trace shortest path entry.ts -> core.ts.
    let trace = graph::trace_shortest_path(&db, "entry.ts", "core.ts", false)?;
    ensure!(trace.found, "trace entry.ts -> core.ts failed to find path");
    let hop_paths: Vec<&str> = trace.hops.iter().map(|h| h.file_path.as_str()).collect();
    ensure!(
        hop_paths == ["src/entry.ts", "src/service.ts", "src/repo.ts", "src/core.ts"],
        "unexpected shortest trace hops: {:?}",
        hop_paths
    );

    drop(db);

    // Also test commands::run_impact and commands::run_trace (text + JSON).
    let impact_txt = commands::run_impact(&repo, "core.ts", 4, false)?;
    ensure!(impact_txt.contains("src/repo.ts") && impact_txt.contains("src/entry.ts"), "run_impact text missing expected files");
    let impact_json = commands::run_impact(&repo, "core.ts", 4, true)?;
    let _: serde_json::Value = serde_json::from_str(&impact_json)
        .map_err(|e| format!("run_impact --json invalid: {e}"))?;

    let trace_txt = commands::run_trace(&repo, "entry.ts", "core.ts", false, false)?;
    ensure!(trace_txt.contains("src/service.ts") && trace_txt.contains("src/repo.ts"), "run_trace text missing intermediate hops");
    let trace_json = commands::run_trace(&repo, "entry.ts", "core.ts", false, true)?;
    let _: serde_json::Value = serde_json::from_str(&trace_json)
        .map_err(|e| format!("run_trace --json invalid: {e}"))?;

    Ok(format!(
        "core.ts rank={:.3} > entry.ts={:.3}, db.rs={:.3} > main.rs={:.3}, hops={}",
        core_f.rank,
        entry_f.rank,
        db_rs.rank,
        main_rs.rank,
        hop_paths.join(" -> ")
    ))
}

// ---------------------------------------------------------------------------
// Test 4: Pack Query, Tokenization (EN+RU), Filters, Budget & Malformed FTS5
// ---------------------------------------------------------------------------
fn test_pack_query_and_token_budget(ws: &StressWorkspace) -> Result<String, String> {
    let repo = ws.make_repo("pack_repo")?;
    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"pack_repo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;

    write_file(
        &repo,
        "src/auth/token_manager.rs",
        r#"/// Менеджер токенов авторизации (AuthTokenManager)
/// Handles session token refresh, rotation, and revocation.
pub struct AuthTokenManager {
    pub ttl_secs: u64,
    pub issuer: String,
    pub rotation_enabled: bool,
}

impl AuthTokenManager {
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            ttl_secs,
            issuer: "ctxmap-auth".to_string(),
            rotation_enabled: true,
        }
    }

    /// Refresh an active user session token and emit a signed payload.
    pub fn refresh_session_token(&self, user_id: &str) -> String {
        let mut buf = String::with_capacity(128);
        buf.push_str(&self.issuer);
        buf.push(':');
        buf.push_str(user_id);
        for round in 0..16 {
            let tag = round * 7 + self.ttl_secs;
            buf.push(':');
            buf.push_str(&tag.to_string());
            if self.rotation_enabled && round % 2 == 0 {
                buf.push('R');
            }
        }
        let checksum: usize = buf.bytes().map(|b| b as usize).sum();
        buf.push(':');
        buf.push_str(&checksum.to_string());
        buf
    }

    /// Revoke an issued token identifier.
    pub fn revoke_token(&self, token_id: &str) -> bool {
        !token_id.is_empty() && token_id.len() >= 4
    }

    pub fn validate_issuer(&self, candidate: &str) -> bool {
        candidate == self.issuer
    }
}
"#,
    )?;

    write_file(
        &repo,
        "src/auth/jwt.ts",
        r#"// JWT token verification and auth helpers
export interface JwtClaims {
    sub: string;
    exp: number;
}

export function verifyAuthToken(raw: string): JwtClaims | null {
    if (!raw.includes(".")) return null;
    return { sub: "user", exp: 9999999 };
}
"#,
    )?;

    write_file(
        &repo,
        "src/billing/invoice.rs",
        r#"pub struct InvoiceCalculator;

impl InvoiceCalculator {
    pub fn compute_total(cents: u64, tax_bps: u64) -> u64 {
        let extra_line_1 = cents / 100;
        let extra_line_2 = extra_line_1 * tax_bps;
        let extra_line_3 = extra_line_2 / 100;
        cents + extra_line_3
    }
}
"#,
    )?;

    // Ensure DB exists for direct `query::run_pack_query` + `commands::run_pack`.
    {
        let mut db = CacheDb::open(&repo)?;
        let _ = scanner::sync_repo(&mut db, false)?;
        graph::rebuild_graph_metrics(&mut db)?;

        // Direct query engine test for malformed FTS5 input.
        let malformed_res = query::run_pack_query(
            &db,
            &repo,
            "\"unbalanced (quote: ^*",
            &PackOptions::default(),
        )?;
        let _ = malformed_res.files.len();
    }

    // camelCase query
    let camel = commands::run_pack(&repo, "AuthTokenManager", 3000, 10, None, None, false, false)?;
    ensure!(camel.contains("token_manager.rs"), "camelCase query missed token_manager.rs");

    // snake_case query
    let snake = commands::run_pack(&repo, "refresh_session_token", 3000, 10, None, None, false, false)?;
    ensure!(snake.contains("refresh_session_token"), "snake_case query missed refresh_session_token");

    // EN+RU natural language queries
    let ru_en = commands::run_pack(
        &repo,
        "как работает AuthTokenManager",
        3000,
        10,
        None,
        None,
        false,
        false,
    )?;
    ensure!(ru_en.contains("AuthTokenManager"), "RU+EN query missed AuthTokenManager");

    let en_nl = commands::run_pack(
        &repo,
        "how does session token refresh work",
        3000,
        10,
        None,
        None,
        false,
        false,
    )?;
    ensure!(en_nl.contains("refresh_session_token"), "EN natural-language query missed refresh_session_token");

    // Budget enforcement: --budget 400 vs --budget 3000
    let pack_400 = commands::run_pack(&repo, "AuthTokenManager refresh_session_token", 400, 10, None, None, false, false)?;
    let pack_3000 = commands::run_pack(&repo, "AuthTokenManager refresh_session_token", 3000, 10, None, None, false, false)?;
    let tok_400 = estimate_tokens(&pack_400);
    let tok_3000 = estimate_tokens(&pack_3000);
    ensure!(
        tok_400 <= 400,
        "budget 400 violated: estimated {} tokens > 400",
        tok_400
    );
    ensure!(
        tok_3000 <= 3000 && tok_3000 > tok_400 && pack_3000.len() > pack_400.len(),
        "budget 3000 did not expand beyond budget 400 (tok_3000={}, tok_400={})",
        tok_3000,
        tok_400
    );

    // --lang filter
    let lang_ts = commands::run_pack(&repo, "token", 3000, 10, None, Some("ts"), false, false)?;
    ensure!(lang_ts.contains("jwt.ts"), "--lang ts missing jwt.ts");
    ensure!(!lang_ts.contains("token_manager.rs"), "--lang ts leaked rust file token_manager.rs");

    // --dir filter
    let dir_billing = commands::run_pack(&repo, "compute_total", 3000, 10, Some("src/billing"), None, false, false)?;
    ensure!(dir_billing.contains("invoice.rs"), "--dir src/billing missing invoice.rs");

    // --no-code
    let no_code = commands::run_pack(&repo, "refresh_session_token", 3000, 10, None, None, true, false)?;
    ensure!(
        !no_code.contains("buf.push_str"),
        "--no-code included code body lines unexpectedly"
    );

    // --json validity
    let json_out = commands::run_pack(&repo, "AuthTokenManager", 3000, 10, None, None, false, true)?;
    let parsed_json: serde_json::Value = serde_json::from_str(&json_out)
        .map_err(|e| format!("run_pack --json invalid JSON: {e}"))?;
    ensure!(parsed_json.is_object(), "run_pack --json not a JSON object");

    // Malformed FTS5 input via commands::run_pack
    let bad_fts = commands::run_pack(&repo, "\"unbalanced (quote: ^*", 1000, 10, None, None, false, false)?;
    ensure!(!bad_fts.is_empty(), "malformed FTS5 command output unexpectedly empty");

    Ok(format!(
        "tok_400={}<=400, tok_3000={}<=3000, filters & malformed FTS5 safe",
        tok_400, tok_3000
    ))
}

// ---------------------------------------------------------------------------
// Test 5: Notes & Stale Detection
// ---------------------------------------------------------------------------
fn test_notes_and_stale_detection(ws: &StressWorkspace) -> Result<String, String> {
    let repo = ws.make_repo("notes_repo")?;
    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"notes_repo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write_file(
        &repo,
        "src/target.rs",
        "pub struct TargetStruct {\n    pub val: i32,\n}\n\npub fn use_target(t: &TargetStruct) -> i32 {\n    t.val\n}\n",
    )?;
    write_file(
        &repo,
        "src/caller.rs",
        "use crate::target::TargetStruct;\n\npub fn call_target() -> i32 {\n    let t = TargetStruct { val: 5 };\n    crate::target::use_target(&t)\n}\n",
    )?;

    // Ensure repo is indexed first.
    let _ = commands::run_status(&repo, false)?;

    let _ = commands::run_note_add(&repo, "repo", "arch", "RepoNote: event-driven architecture")?;
    let _ = commands::run_note_add(
        &repo,
        "file:src/target.rs",
        "warn",
        "FileNote: legacy target module",
    )?;
    let _ = commands::run_note_add(
        &repo,
        "symbol:TargetStruct",
        "todo",
        "SymbolNote: migrate TargetStruct fields",
    )?;

    // Verify notes appear across map, pack, focus, impact, note search.
    let map_out = commands::run_map(&repo, 3000, 3, None, None, false, false)?;
    ensure!(map_out.contains("RepoNote:"), "run_map missing repo note");

    let pack_out = commands::run_pack(&repo, "TargetStruct", 3000, 10, None, None, false, false)?;
    ensure!(
        pack_out.contains("FileNote:") || pack_out.contains("SymbolNote:"),
        "run_pack missing attached notes"
    );

    let focus_file = commands::run_focus(&repo, "src/target.rs", false, 3000, false)?;
    ensure!(focus_file.contains("FileNote:"), "run_focus(file) missing FileNote");

    let focus_sym = commands::run_focus(&repo, "TargetStruct", true, 3000, false)?;
    ensure!(focus_sym.contains("SymbolNote:"), "run_focus(symbol) missing SymbolNote");

    let impact_out = commands::run_impact(&repo, "src/target.rs", 3, false)?;
    ensure!(
        impact_out.contains("FileNote:") || impact_out.contains("SymbolNote:"),
        "run_impact missing notes in blast radius"
    );

    let search_out = commands::run_note_search(&repo, "migrate TargetStruct", false)?;
    ensure!(search_out.contains("SymbolNote:"), "run_note_search missed SymbolNote");

    // Delete anchored file & re-sync -> notes anchored to file/symbol become stale!
    fs::remove_file(repo.join("src/target.rs"))
        .map_err(|e| format!("remove src/target.rs failed: {e}"))?;
    {
        let mut db = CacheDb::open(&repo)?;
        let _ = scanner::sync_repo(&mut db, false)?;
        graph::rebuild_graph_metrics(&mut db)?;
        let notes = db.list_notes(None)?;
        let stale_file = notes.iter().find(|n| n.target == "file:src/target.rs");
        let stale_sym = notes.iter().find(|n| n.target == "symbol:TargetStruct");
        let fresh_repo = notes.iter().find(|n| n.target == "repo");
        ensure!(stale_file.is_some_and(|n| n.stale), "file:src/target.rs note not marked stale=true");
        ensure!(stale_sym.is_some_and(|n| n.stale), "symbol:TargetStruct note not marked stale=true");
        ensure!(fresh_repo.is_some_and(|n| !n.stale), "repo note wrongly marked stale");
    }

    let list_json = commands::run_note_list(&repo, None, true)?;
    let list_val: serde_json::Value = serde_json::from_str(&list_json)
        .map_err(|e| format!("note list --json invalid: {e}"))?;
    let list_arr = list_val
        .as_array()
        .or_else(|| list_val.get("notes").and_then(|v| v.as_array()))
        .ok_or_else(|| format!("unexpected note list JSON structure: {}", list_json))?;
    ensure!(
        list_arr
            .iter()
            .any(|v| v.get("stale").and_then(|s| s.as_bool()) == Some(true)),
        "note list JSON missing stale=true entry"
    );

    let list_txt = commands::run_note_list(&repo, None, false)?;
    ensure!(
        list_txt.to_ascii_lowercase().contains("stale"),
        "note list text output missing stale marker"
    );

    // Remove a note via run_note_rm and verify removal.
    let target_id = list_arr
        .iter()
        .find(|v| v.get("target").and_then(|t| t.as_str()) == Some("file:src/target.rs"))
        .and_then(|v| v.get("id").and_then(|i| i.as_i64()))
        .ok_or("failed to find note id in JSON")?;
    let _ = commands::run_note_rm(&repo, target_id)?;

    let list_after = commands::run_note_list(&repo, None, false)?;
    ensure!(!list_after.contains("FileNote:"), "removed FileNote still appears in note list");

    Ok(format!("added 3 notes, stale detection verified, removed id={}", target_id))
}

// ---------------------------------------------------------------------------
// Test 6: Git Integration & Dirty Diff Symbol Mapping
// ---------------------------------------------------------------------------
fn test_git_integration_and_diff_symbols(ws: &StressWorkspace) -> Result<String, String> {
    // 1. Non-git folder must succeed gracefully.
    let non_git = ws.make_repo("non_git_repo")?;
    write_file(&non_git, "Cargo.toml", "[package]\nname=\"nongit\"\nversion=\"0.1.0\"\n")?;
    write_file(&non_git, "src/lib.rs", "pub fn lonely() -> i32 { 1 }\n")?;
    let nongit_out = commands::run_git(&non_git, 5, None, false)?;
    ensure!(!nongit_out.is_empty(), "non-git run_git returned empty output");

    // 2. Real git repo with 2 commits and a dirty working-tree function edit.
    let repo = ws.make_repo("git_repo")?;
    run_git_cmd(&repo, &["init", "-q"])?;
    run_git_cmd(&repo, &["config", "user.name", "Stress Tester"])?;
    run_git_cmd(&repo, &["config", "user.email", "stress@ctxmap.local"])?;
    run_git_cmd(&repo, &["config", "commit.gpgsign", "false"])?;

    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"git_repo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write_file(
        &repo,
        "src/calc.rs",
        r#"pub fn alpha_calc(x: i32) -> i32 {
    x + 1
}

pub fn compute_checksum_v2(data: &[u8]) -> u32 {
    let mut acc: u32 = 0;
    for &b in data {
        acc = acc.wrapping_add(b as u32);
    }
    acc
}
"#,
    )?;
    run_git_cmd(&repo, &["add", "."])?;
    run_git_cmd(&repo, &["commit", "-q", "-m", "feat: initial calculator"])?;

    // Commit 2 touches src/calc.rs again so hotspot touches >= 2.
    write_file(
        &repo,
        "src/calc.rs",
        r#"pub fn alpha_calc(x: i32) -> i32 {
    x + 2
}

pub fn compute_checksum_v2(data: &[u8]) -> u32 {
    let mut acc: u32 = 0;
    for &b in data {
        acc = acc.wrapping_add(b as u32);
    }
    acc
}
"#,
    )?;
    run_git_cmd(&repo, &["add", "src/calc.rs"])?;
    run_git_cmd(&repo, &["commit", "-q", "-m", "fix: bump alpha_calc offset"])?;

    // Now modify ONLY `compute_checksum_v2` body in the working tree without committing.
    write_file(
        &repo,
        "src/calc.rs",
        r#"pub fn alpha_calc(x: i32) -> i32 {
    x + 2
}

pub fn compute_checksum_v2(data: &[u8]) -> u32 {
    let mut acc: u32 = 17;
    for &b in data {
        acc = acc.wrapping_mul(31).wrapping_add(b as u32);
    }
    acc ^ 0x55
}
"#,
    )?;

    // Sync DB on dirty tree so symbol line ranges match current working tree, then check git_info & commands::run_git.
    {
        let mut db = CacheDb::open(&repo)?;
        let _ = scanner::sync_repo(&mut db, false)?;
        let overview = git_info::collect_git_overview(&repo, &db, 10);
        ensure!(overview.is_git_repo, "expected is_git_repo=true");
        ensure!(!overview.branch.is_empty(), "expected non-empty branch");
        ensure!(overview.recent_commits.len() >= 2, "expected >= 2 commits");
        ensure!(
            overview.hotspots.iter().any(|h| h.path == "src/calc.rs" && h.touches >= 2),
            "expected src/calc.rs hotspot >= 2 touches, got {:?}",
            overview.hotspots
        );
        let dirty = overview
            .dirty_files
            .iter()
            .find(|d| d.path == "src/calc.rs")
            .ok_or_else(|| format!("src/calc.rs missing from dirty_files: {:?}", overview.dirty_files))?;
        ensure!(
            dirty.changed_symbols.iter().any(|s| s == "compute_checksum_v2"),
            "expected dirty changed_symbols to include compute_checksum_v2, got {:?}",
            dirty.changed_symbols
        );
        ensure!(
            !dirty.changed_symbols.iter().any(|s| s == "alpha_calc"),
            "untouched symbol alpha_calc wrongly marked dirty: {:?}",
            dirty.changed_symbols
        );
    }

    let git_txt = commands::run_git(&repo, 10, None, false)?;
    ensure!(git_txt.contains("compute_checksum_v2"), "run_git output missing changed symbol compute_checksum_v2");
    ensure!(git_txt.contains("fix: bump alpha_calc offset"), "run_git output missing commit subject");
    ensure!(git_txt.contains("src/calc.rs"), "run_git output missing hotspot src/calc.rs");

    let git_json = commands::run_git(&repo, 10, None, true)?;
    let val: serde_json::Value = serde_json::from_str(&git_json)
        .map_err(|e| format!("run_git --json invalid JSON: {e}"))?;
    ensure!(
        val.get("is_git_repo").and_then(|b| b.as_bool()) == Some(true),
        "run_git --json missing is_git_repo=true"
    );

    Ok("non-git graceful + real git branch/commits/hotspots/dirty diff->compute_checksum_v2".to_string())
}

// ---------------------------------------------------------------------------
// Test 7: Scale (500 files, ~45K lines) & Concurrency Stress (6 WAL Readers)
// ---------------------------------------------------------------------------
fn generate_scale_file_content(idx: usize) -> (String, String) {
    let mod_idx = idx / 100;
    let prev = if idx > 0 { idx - 1 } else { 0 };
    match idx % 5 {
        0 => {
            // Rust (~90 lines)
            let mut s = format!(
                "//! Synthetic Rust module {idx}\nuse std::collections::HashMap;\n\npub struct ScaleRust_{idx} {{\n    pub id: usize,\n    pub weight: u64,\n}}\n\nimpl ScaleRust_{idx} {{\n    pub fn new(id: usize) -> Self {{\n        Self {{ id, weight: (id as u64) * 3 }}\n    }}\n\n    pub fn compute_rust_{idx}(&self, factor: u64) -> u64 {{\n        let mut acc = self.weight + factor;\n"
            );
            for line in 0..75 {
                s.push_str(&format!("        acc = acc.wrapping_add({});\n", line + (idx % 17)));
            }
            s.push_str("        acc\n    }\n}\n");
            if idx > 0 {
                s.push_str(&format!(
                    "\npub fn bridge_rust_{idx}() -> usize {{\n    let _m: HashMap<usize, usize> = HashMap::new();\n    {}\n}}\n",
                    prev
                ));
            }
            (format!("src/mod_{mod_idx}/rs_unit_{idx:03}.rs"), s)
        }
        1 => {
            // TypeScript (~90 lines)
            let import_line = if idx >= 5 {
                let target_idx = idx - 5;
                let target_mod = target_idx / 100;
                if target_mod == mod_idx {
                    format!("import {{ computeTs_{target_idx} }} from \"./ts_unit_{target_idx:03}\";\n\n")
                } else {
                    format!("import {{ computeTs_{target_idx} }} from \"../mod_{target_mod}/ts_unit_{target_idx:03}\";\n\n")
                }
            } else {
                String::new()
            };
            let mut s = format!(
                "{import_line}export interface ScaleTsCfg_{idx} {{\n    code: number;\n}}\n\nexport function computeTs_{idx}(input: number): number {{\n    let total = input;\n"
            );
            for line in 0..79 {
                s.push_str(&format!("    total += {};\n", (line + idx) % 13));
            }
            if idx >= 5 {
                let target_idx = idx - 5;
                s.push_str(&format!("    total += computeTs_{target_idx}(1);\n"));
            }
            s.push_str("    return total;\n}\n");
            (format!("src/mod_{mod_idx}/ts_unit_{idx:03}.ts"), s)
        }
        2 => {
            // Python (~90 lines)
            let mut s = format!(
                "class ScalePyWorker_{idx}:\n    def execute_{idx}(self, x: int) -> int:\n        acc = x\n"
            );
            for line in 0..87 {
                s.push_str(&format!("        acc += {}\n", (line * 2 + idx) % 19));
            }
            s.push_str("        return acc\n");
            (format!("src/mod_{mod_idx}/py_unit_{idx:03}.py"), s)
        }
        3 => {
            // C++ (~90 lines)
            let mut s = format!(
                "namespace ScaleMod{mod_idx} {{\nstruct ScaleCpp_{idx} {{\n    int value;\n    int run_{idx}(int x) {{\n        int acc = x + value;\n"
            );
            for line in 0..81 {
                s.push_str(&format!("        acc += {};\n", (line + idx) % 11));
            }
            s.push_str("        return acc;\n    }\n};\n}\n");
            (format!("src/mod_{mod_idx}/cpp_unit_{idx:03}.cpp"), s)
        }
        _ => {
            // Go (~90 lines)
            let mut s = format!(
                "package mod{mod_idx}\n\ntype ScaleGo_{idx} struct {{\n    Seed int\n}}\n\nfunc (g *ScaleGo_{idx}) RunGo_{idx}(v int) int {{\n    acc := g.Seed + v\n"
            );
            for line in 0..81 {
                s.push_str(&format!("    acc += {}\n", (line + idx) % 23));
            }
            s.push_str("    return acc\n}\n");
            (format!("src/mod_{mod_idx}/go_unit_{idx:03}.go"), s)
        }
    }
}

fn test_scale_and_concurrency_stress(ws: &StressWorkspace) -> Result<String, String> {
    let repo = ws.make_repo("scale_repo")?;
    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"scale_repo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write_file(
        &repo,
        "package.json",
        "{\"name\":\"scale-repo\",\"version\":\"0.1.0\"}\n",
    )?;

    let mut total_lines = 0usize;
    // Generate 498 generated code files + 2 manifest files = 500 files total (~45,000 lines).
    for idx in 0..498 {
        let (rel, content) = generate_scale_file_content(idx);
        total_lines += content.lines().count();
        write_file(&repo, &rel, &content)?;
    }

    // 1. Cold full index benchmark (< 15,000 ms).
    let cold_start = Instant::now();
    let cold_sync = {
        let mut db = CacheDb::open(&repo)?;
        let sync = scanner::sync_repo(&mut db, false)?;
        graph::rebuild_graph_metrics(&mut db)?;
        sync
    };
    let cold_ms = cold_start.elapsed().as_millis();
    ensure!(
        cold_sync.total_files == 500,
        "expected 500 indexed files, got {}",
        cold_sync.total_files
    );
    ensure!(
        total_lines >= 45_000,
        "expected >= 45,000 lines generated, got {}",
        total_lines
    );
    ensure!(
        cold_ms < 15_000,
        "cold full index took {}ms >= 15000ms limit",
        cold_ms
    );

    // 2. Warm zero-change sync benchmark (< 1,500 ms).
    let warm_start = Instant::now();
    let warm_sync = {
        let mut db = CacheDb::open(&repo)?;
        scanner::sync_repo(&mut db, false)?
    };
    let warm_ms = warm_start.elapsed().as_millis();
    ensure!(
        warm_sync.added == 0 && warm_sync.modified == 0 && warm_sync.removed == 0,
        "expected 0 changes on warm sync, got +{}/~{}/-{}",
        warm_sync.added,
        warm_sync.modified,
        warm_sync.removed
    );
    ensure!(
        warm_ms < 1_500,
        "warm no-op sync took {}ms >= 1500ms limit",
        warm_ms
    );

    // 3. 1-file incremental edit sync benchmark (< 1,500 ms).
    let (_, mut edited_content) = generate_scale_file_content(1);
    edited_content.push_str("\n// incremental scale test edit\nexport const SCALE_EDITED_FLAG = true;\n");
    write_file(&repo, "src/mod_0/ts_unit_001.ts", &edited_content)?;

    let inc_start = Instant::now();
    let inc_sync = {
        let mut db = CacheDb::open(&repo)?;
        let sync = scanner::sync_repo(&mut db, false)?;
        graph::rebuild_graph_metrics(&mut db)?;
        sync
    };
    let inc_ms = inc_start.elapsed().as_millis();
    ensure!(
        inc_sync.modified == 1 && inc_sync.added == 0 && inc_sync.removed == 0,
        "expected +0 ~1 -0 on 1-file edit, got +{} ~{} -{}",
        inc_sync.added,
        inc_sync.modified,
        inc_sync.removed
    );
    ensure!(
        inc_ms < 1_500,
        "1-file incremental sync took {}ms >= 1500ms limit",
        inc_ms
    );

    // 4. Concurrency stress: 6 parallel threads running map/pack/focus/impact/trace/status simultaneously.
    let results: Vec<Result<(), String>> = std::thread::scope(|scope| {
        let r = &repo;
        let handles = vec![
            scope.spawn(move || {
                let out = commands::run_map(r, 1800, 3, None, None, false, false)?;
                if out.is_empty() {
                    return Err("concurrent map empty".to_string());
                }
                Ok(())
            }),
            scope.spawn(move || {
                let out = commands::run_pack(r, "computeTs_251 ScaleRust", 2500, 10, None, None, false, false)?;
                if out.is_empty() {
                    return Err("concurrent pack empty".to_string());
                }
                Ok(())
            }),
            scope.spawn(move || {
                let out = commands::run_focus(r, "computeTs_251", true, 2200, false)?;
                if !out.contains("computeTs_251") {
                    return Err("concurrent focus missed computeTs_251".to_string());
                }
                Ok(())
            }),
            scope.spawn(move || {
                let out = commands::run_impact(r, "src/mod_0/ts_unit_001.ts", 3, false)?;
                if out.is_empty() {
                    return Err("concurrent impact empty".to_string());
                }
                Ok(())
            }),
            scope.spawn(move || {
                let out = commands::run_trace(
                    r,
                    "src/mod_0/ts_unit_011.ts",
                    "src/mod_0/ts_unit_001.ts",
                    false,
                    false,
                )?;
                if !out.contains("ts_unit_001.ts") {
                    return Err(format!("concurrent trace unexpected output: {out}"));
                }
                Ok(())
            }),
            scope.spawn(move || {
                let out = commands::run_status(r, true)?;
                let _: serde_json::Value = serde_json::from_str(&out)
                    .map_err(|e| format!("concurrent status JSON error: {e}"))?;
                Ok(())
            }),
        ];

        handles
            .into_iter()
            .map(|h| match h.join() {
                Ok(res) => res,
                Err(_) => Err("concurrent worker thread panicked".to_string()),
            })
            .collect()
    });

    for (idx, res) in results.into_iter().enumerate() {
        if let Err(err) = res {
            return Err(format!("concurrent thread #{} failed: {}", idx, err));
        }
    }

    Ok(format!(
        "500 files (~{} lines): cold={}ms, warm={}ms, inc_1file={}ms, 6 concurrent WAL threads OK",
        total_lines, cold_ms, warm_ms, inc_ms
    ))
}

// ---------------------------------------------------------------------------
// Test 8: Cache Lifecycle (`cache list`, `cache rebuild`, `cache clean`)
// ---------------------------------------------------------------------------
fn test_cache_lifecycle(ws: &StressWorkspace) -> Result<String, String> {
    let repo = ws.make_repo("cache_repo")?;
    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"cache_repo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write_file(
        &repo,
        "src/lib.rs",
        "pub fn cache_probe() -> bool {\n    true\n}\n",
    )?;

    // Open & sync repo.
    let db_path = {
        let mut db = CacheDb::open(&repo)?;
        let _ = scanner::sync_repo(&mut db, false)?;
        graph::rebuild_graph_metrics(&mut db)?;
        db.db_path().to_path_buf()
    };
    ensure!(db_path.exists(), "expected DB file {} to exist", db_path.display());

    // cache list (text + json)
    let list_txt = commands::run_cache_list(false)?;
    ensure!(list_txt.contains("cache_repo"), "cache list text missing cache_repo");
    let list_json = commands::run_cache_list(true)?;
    let val: serde_json::Value = serde_json::from_str(&list_json)
        .map_err(|e| format!("cache list --json invalid: {e}"))?;
    let list_str = val.to_string();
    ensure!(
        list_str.contains("cache_repo"),
        "cache list JSON missing cache_repo: {}",
        list_str
    );

    // cache rebuild
    let rebuild_out = commands::run_cache_rebuild(&repo)?;
    ensure!(!rebuild_out.is_empty(), "cache rebuild output empty");
    {
        let db = CacheDb::open(&repo)?;
        let syms = db.find_symbols_by_name("cache_probe")?;
        ensure!(syms.len() == 1, "cache rebuild lost symbol cache_probe");
    }

    // cache clean for single repo -> removes .db, -wal, -shm
    let clean_out = commands::run_cache_clean(Some(&repo), false)?;
    ensure!(!clean_out.is_empty(), "cache clean output empty");

    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
    ensure!(!db_path.exists(), ".db file still exists after cache clean: {}", db_path.display());
    ensure!(!wal_path.exists(), "-wal file still exists after cache clean: {}", wal_path.display());
    ensure!(!shm_path.exists(), "-shm file still exists after cache clean: {}", shm_path.display());

    // cache list should no longer list cache_repo
    let list_after = commands::run_cache_list(true)?;
    ensure!(
        !list_after.contains("cache_repo"),
        "cache_repo still present in cache list after clean"
    );

    // Also verify `cache clean --all` cleans remaining caches in our isolated CTXMAP_CACHE_DIR.
    let clean_all_out = commands::run_cache_clean(None, true)?;
    ensure!(!clean_all_out.is_empty(), "cache clean --all returned empty");
    let remaining = CacheDb::list_cached_repos()?;
    ensure!(
        remaining.is_empty(),
        "expected 0 cached repos after cache clean --all, got {}",
        remaining.len()
    );

    Ok("cache list/rebuild/clean removed .db + -wal + -shm cleanly".to_string())
}

// ---------------------------------------------------------------------------
// Runner Entrypoint
// ---------------------------------------------------------------------------
fn main() {
    let ws = match StressWorkspace::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("stress_tester bootstrap error: {e}");
            std::process::exit(1);
        }
    };

    // Isolate CTXMAP_CACHE_DIR & CTXMAP_LOG_PATH BEFORE logger initialization or any DB open.
    let app_log = ws.cache_home.join("AppLogs.txt");
    std::env::set_var("CTXMAP_CACHE_DIR", &ws.cache_home);
    std::env::set_var("CTXMAP_LOG_PATH", &app_log);
    logger::init_logger();

    let log_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("TestLogs.txt");
    let mut tlog = match TestLogger::new(&log_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("stress_tester logger init error: {e}");
            let _ = ws.cleanup();
            std::process::exit(1);
        }
    };

    tlog.log("=== CtxMap Offline StressTester ===");
    tlog.log(&format!("Workspace: {}", ws.root.display()));
    tlog.log(&format!("CacheDir : {}", ws.cache_home.display()));
    tlog.log(&format!("LogFile  : {}", log_path.display()));
    tlog.log("");

    type TestFn = fn(&StressWorkspace) -> Result<String, String>;
    let suites: [(&str, TestFn); 8] = [
        ("test_multilang_parsers", test_multilang_parsers),
        ("test_incremental_sync_and_isolation", test_incremental_sync_and_isolation),
        ("test_graph_pagerank_impact_trace", test_graph_pagerank_impact_trace),
        ("test_pack_query_and_token_budget", test_pack_query_and_token_budget),
        ("test_notes_and_stale_detection", test_notes_and_stale_detection),
        ("test_git_integration_and_diff_symbols", test_git_integration_and_diff_symbols),
        ("test_scale_and_concurrency_stress", test_scale_and_concurrency_stress),
        ("test_cache_lifecycle", test_cache_lifecycle),
    ];

    let total_start = Instant::now();
    let mut passed = 0usize;
    let mut failed = 0usize;

    for (name, func) in suites {
        let start = Instant::now();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func(&ws)));
        let dur_ms = start.elapsed().as_millis();

        match outcome {
            Ok(Ok(detail)) => {
                passed += 1;
                tlog.log(&format!("[PASS] {name} ({dur_ms}ms) — {detail}"));
            }
            Ok(Err(err)) => {
                failed += 1;
                tlog.log(&format!("[FAIL] {name} ({dur_ms}ms) — {err}"));
            }
            Err(_) => {
                failed += 1;
                tlog.log(&format!("[FAIL] {name} ({dur_ms}ms) — PANICKED"));
            }
        }
    }

    let total_ms = total_start.elapsed().as_millis();
    tlog.log("");

    let cleanup_res = ws.cleanup();
    match &cleanup_res {
        Ok(()) => tlog.log("Cleanup: temp workspace removed cleanly."),
        Err(e) => tlog.log(&format!("Cleanup WARNING: {e}")),
    }

    tlog.log(&format!(
        "Summary: {passed}/{} passed, {failed} failed (total {total_ms}ms)",
        suites.len()
    ));

    if failed > 0 || cleanup_res.is_err() {
        std::process::exit(1);
    }
}
