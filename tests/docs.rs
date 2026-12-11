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

#[test]
fn donation_warning_in_send_docs() {
    let warning = "Warning: donation transfers are less safe than standard transfers because the \
                   Bitcoin transaction is broadcast without confirmation that the recipients \
                   have successfully received and validated the consignment. This may result in \
                   irreversible asset loss. Standard transfers (`donation` set to false) are \
                   recommended for general-purpose payments.";
    let rust_warning = format!(
        "<div class=\"warning\">{}</div>",
        warning.replace("`donation`", "<tt>donation</tt>")
    );
    let mut errs = vec![];
    for (file, end, warning) in [
        (
            "src/wallet/online.rs",
            "[`send_end`](Wallet::send_end)",
            &*rust_warning,
        ),
        ("bindings/wasm/src/lib.rs", "`sendEnd`", warning),
    ] {
        let rule = format!(
            "If `donation` is true, {end} broadcasts the transaction as soon as it is ready, \
             without an ACK from the recipients. If `donation` is false, all recipients must ACK \
             the transfer before the broadcast."
        );
        let src = read(file);
        let (before, _) = src.split_once("pub async fn send_begin(").unwrap();
        let docs = before
            .rsplit("\n\n")
            .next()
            .unwrap()
            .lines()
            .filter_map(|l| l.trim().strip_prefix("///").map(str::trim))
            .collect::<Vec<_>>()
            .join("\n");
        let paragraphs: Vec<String> = docs.split("\n\n").map(|p| p.replace('\n', " ")).collect();
        if !paragraphs.windows(2).any(|w| *w == [&*rule, warning]) {
            errs.push(format!(
                "{file}: the sendBegin docs lack the donation rule followed by its warning"
            ));
        }
    }
    assert_none(errs);
}
