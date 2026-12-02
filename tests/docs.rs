//! Check the README, the examples and the build script against the code.
#![cfg(not(target_arch = "wasm32"))]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn read(rel: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)).unwrap()
}

fn assert_none(errs: Vec<String>) {
    assert!(errs.is_empty(), "\n{}", errs.join("\n"));
}

#[test]
fn cargo_features_table() {
    let readme = read("README.md");
    let mut rows = BTreeMap::new();
    let section = readme.split("## Cargo features").nth(1).unwrap();
    for l in section.lines().take_while(|l| !l.starts_with("## ")) {
        let cells: Vec<&str> = l.split('|').map(str::trim).collect();
        if cells.len() > 3 && cells[1].starts_with('`') {
            rows.insert(cells[1].trim_matches('`').to_string(), cells[2] == "yes");
        }
    }
    let toml = read("Cargo.toml");
    let features = toml.split("\n[features]\n").nth(1).unwrap();
    let (mut names, mut default) = (BTreeSet::new(), BTreeSet::new());
    for l in features.lines().take_while(|l| !l.starts_with('[')) {
        if let Some((k, v)) = l.split_once(" = ")
            && !l.starts_with([' ', '"', ']'])
        {
            if k == "default" {
                default.extend(v.split('"').skip(1).step_by(2).map(String::from));
            } else {
                names.insert(k.to_string());
            }
        }
    }
    let mut errs = vec![];
    if rows.keys().cloned().collect::<BTreeSet<_>>() != names {
        errs.push(format!(
            "README features {:?} != Cargo.toml {names:?}",
            rows.keys()
        ));
    }
    for (name, yes) in &rows {
        if *yes != default.contains(name) {
            errs.push(format!(
                "README: `{name}` default is {yes}, Cargo.toml says {}",
                !yes
            ));
        }
    }
    assert_none(errs);
}

#[test]
fn example_paths_exist() {
    let mut errs = vec![];
    for (file, prefix) in [
        ("bindings/wasm/build.sh", "examples/"),
        ("README.md", "bindings/wasm/examples/"),
    ] {
        for (n, l) in read(file).lines().enumerate() {
            for (p, _) in l.match_indices(prefix) {
                let rest = &l[p + prefix.len()..];
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                    .collect();
                if rest[name.len()..].starts_with(".html") {
                    let path = format!("bindings/wasm/examples/{name}.html");
                    if !Path::new(env!("CARGO_MANIFEST_DIR")).join(&path).exists() {
                        errs.push(format!("{file}:{}: {path} does not exist", n + 1));
                    }
                }
            }
        }
    }
    assert_none(errs);
}

#[test]
fn stale_docs_gone() {
    const EX: &str = "bindings/wasm/examples/index.html";
    let stale = [
        ("README.md", "restoreBackup(backupBytes"),
        ("README.md", "// keys: { mnemonic, accountXpubVanilla"),
        ("README.md", "// result: { txid, batchTransferIdx }"),
        ("README.md", "backupRequired }"),
        (EX, "{ mnemonic, accountXpubVanilla"),
        (EX, "wallet.backup(backupPath"),
        (EX, "null, null, 1.5)"),
        (EX, "issueAssetNia(online"),
        (EX, "null, null, Math.floor"),
        (EX, "transportEndpoints\"]"),
        (EX, "[PROXY_URL]"),
        (EX, "proxyOk"),
    ];
    let errs = stale
        .iter()
        .filter(|(f, s)| read(f).contains(s))
        .map(|(f, s)| format!("{f}: {s}"))
        .collect();
    assert_none(errs);
}

#[test]
fn crate_lints_not_allowed() {
    let errs = read("src/lib.rs")
        .lines()
        .enumerate()
        .filter(|(_, l)| {
            l.starts_with("#![allow(") && (l.contains("dead_code") || l.contains("unused_imports"))
        })
        .map(|(n, l)| format!("src/lib.rs:{}: {l}", n + 1))
        .collect();
    assert_none(errs);
}
