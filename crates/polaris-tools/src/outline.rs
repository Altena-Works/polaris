//! `read` with `mode=outline` (request economy M3, 2026-11-17): the structure
//! of a file, not its contents, so the layout of a project can be learned
//! without carrying file bodies through every later request. Deterministic
//! line rules per file type; no model call and no new dependency. The text
//! comes from `read`'s own admission, so denials are the same as `full`.

use std::path::Path;

/// Kept under tool memory's 8 KB threshold, so an outline is never stubbed.
pub const OUTLINE_BYTES: usize = 6 * 1024;
const LINE_CHARS: usize = 200;

/// The first line of every outline.
pub const HEADER: &str =
    "Structure only (not file contents); read mode=full before editing or citing behavior.";

/// Renders the outline of `text`, read from `path`.
pub fn render(path: &Path, text: &str) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let mut out = format!("{HEADER}\n{} lines, {} bytes\n", lines.len(), text.len());
    let body = match ext.as_str() {
        "json" => json_outline(text),
        "csv" | "tsv" => table_outline(&lines),
        _ => match kept_lines(&ext, &lines) {
            Some(kept) => kept,
            None => return out,
        },
    };
    let mut dropped = 0usize;
    for line in body.lines() {
        // Stop at the first line that does not fit, so the outline is a prefix.
        if dropped > 0 || out.len() + line.len() + 1 > OUTLINE_BYTES {
            dropped += 1;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if dropped > 0 {
        out.push_str(&format!("(outline cut: {dropped} more lines)\n"));
    }
    out
}

/// Line-numbered definitions, headings or keys; `None` for a type with no
/// rule (the outline is then only the size line).
fn kept_lines(ext: &str, lines: &[&str]) -> Option<String> {
    let out = match ext {
        "py" => numbered(lines, |l| {
            definition(l, 4, &["def ", "async def ", "class "])
        }),
        "rs" => numbered(lines, |l| {
            let t = strip_visibility(l.trim_start());
            indent(l) <= 4
                && [
                    "fn ",
                    "async fn ",
                    "unsafe fn ",
                    "const fn ",
                    "extern ",
                    "struct ",
                    "enum ",
                    "trait ",
                    "unsafe trait ",
                    "impl ",
                    "impl<",
                    "unsafe impl",
                    "mod ",
                    "type ",
                    "const ",
                    "static ",
                    "macro_rules!",
                ]
                .iter()
                .any(|k| t.starts_with(k))
        }),
        // Top level only: inside a body, `const` and `let` are statements.
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" => numbered(lines, |l| {
            let t = l.strip_prefix("export ").unwrap_or(l);
            let t = t.strip_prefix("default ").unwrap_or(t);
            [
                "function ",
                "async function ",
                "class ",
                "abstract class ",
                "interface ",
                "type ",
                "enum ",
                "const ",
                "let ",
            ]
            .iter()
            .any(|k| t.starts_with(k))
        }),
        "go" => numbered(lines, |l| {
            definition(l, 0, &["func ", "type ", "var ", "const "])
        }),
        "c" | "cc" | "cpp" | "cxx" => numbered(lines, |l| c_line(l, false)),
        // A header's signatures are its prototypes.
        "h" | "hpp" => numbered(lines, |l| c_line(l, true)),
        "sh" | "bash" | "zsh" => numbered(lines, |l| {
            let t = l.trim_start();
            t.starts_with("function ") || (t.contains("()") && t.trim_end().ends_with('{'))
        }),
        "md" | "markdown" => {
            let mut fenced = false;
            numbered(lines, |l| {
                let t = l.trim_start();
                if t.starts_with("```") || t.starts_with("~~~") {
                    fenced = !fenced;
                    return false;
                }
                !fenced && l.starts_with('#')
            })
        }
        "yaml" | "yml" => numbered(lines, |l| {
            indent(l) == 0 && !l.starts_with('#') && !l.starts_with('-') && l.contains(':')
        }),
        // Table headers, and the keys above the first table.
        "toml" => {
            let mut in_table = false;
            numbered(lines, |l| {
                if l.starts_with('[') {
                    in_table = true;
                    return true;
                }
                !in_table && indent(l) == 0 && !l.starts_with('#') && l.contains('=')
            })
        }
        _ => return None,
    };
    Some(out)
}

fn numbered(lines: &[&str], mut keep: impl FnMut(&str) -> bool) -> String {
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| keep(l))
        .map(|(i, l)| format!("{}\t{}", i + 1, clip(l.trim_end())))
        .collect::<Vec<_>>()
        .join("\n")
}

fn c_line(l: &str, prototypes: bool) -> bool {
    let t = l.trim_end();
    indent(l) == 0
        && !t.is_empty()
        && ([
            "struct ", "typedef ", "enum ", "union ", "#define ", "class ",
        ]
        .iter()
        .any(|k| t.starts_with(k))
            || (t.contains('(')
                && (prototypes || !t.ends_with(';'))
                && !t.starts_with('#')
                && !t.starts_with("//")
                && !t.starts_with('}')))
}

fn definition(line: &str, max_indent: usize, keys: &[&str]) -> bool {
    indent(line) <= max_indent && keys.iter().any(|k| line.trim_start().starts_with(k))
}

fn strip_visibility(t: &str) -> &str {
    if let Some(rest) = t.strip_prefix("pub(") {
        return rest.split_once(") ").map_or(t, |(_, r)| r);
    }
    t.strip_prefix("pub ").unwrap_or(t)
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn clip(line: &str) -> String {
    if line.chars().count() <= LINE_CHARS {
        return line.to_owned();
    }
    let cut: String = line.chars().take(LINE_CHARS).collect();
    format!("{cut} …")
}

/// Top-level keys with their types; arrays with their length.
fn json_outline(text: &str) -> String {
    fn kind(v: &serde_json::Value) -> String {
        match v {
            serde_json::Value::Null => "null".into(),
            serde_json::Value::Bool(_) => "bool".into(),
            serde_json::Value::Number(_) => "number".into(),
            serde_json::Value::String(_) => "string".into(),
            serde_json::Value::Array(a) => format!("array[{}]", a.len()),
            serde_json::Value::Object(o) => format!("object{{{} keys}}", o.len()),
        }
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(map)) => map
            .iter()
            .map(|(k, v)| format!("{}: {}", clip(k), kind(v)))
            .collect::<Vec<_>>()
            .join("\n"),
        Ok(serde_json::Value::Array(items)) => {
            let first = items.first().map(|v| match v {
                serde_json::Value::Object(o) => {
                    let keys: Vec<_> = o.keys().map(|k| clip(k)).collect();
                    format!("items are objects with keys: {}", keys.join(", "))
                }
                other => format!("items are {}", kind(other)),
            });
            format!("array of {}\n{}", items.len(), first.unwrap_or_default())
        }
        Ok(other) => kind(&other),
        Err(_) => "(not valid JSON; read mode=full)".into(),
    }
}

/// The header row and the number of data rows.
fn table_outline(lines: &[&str]) -> String {
    match lines.first() {
        Some(header) => format!(
            "1\t{}\n({} data rows)",
            clip(header),
            lines.len().saturating_sub(1)
        ),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outline(name: &str, text: &str) -> String {
        render(Path::new(name), text)
    }

    #[test]
    fn python_keeps_definitions_with_line_numbers_and_drops_bodies() {
        let out = outline(
            "m.py",
            "import os\n\nclass Store:\n    def get(self, key):\n        return self.data[key]\n\nasync def main():\n    await run()\n",
        );
        assert!(out.starts_with(HEADER), "{out}");
        assert!(out.contains("8 lines,"), "{out}");
        assert!(
            out.contains("3\tclass Store:\n4\t    def get(self, key):\n7\tasync def main():\n"),
            "{out}"
        );
        assert!(!out.contains("return self.data"), "{out}");
        assert!(!out.contains("await run()"), "{out}");
        assert!(!out.contains("import os"), "{out}");
    }

    #[test]
    fn rust_keeps_items_and_impl_methods_but_not_statements() {
        let out = outline(
            "lib.rs",
            "use std::io;\npub struct A;\nimpl A {\n    pub fn new() -> Self {\n        let x = 1;\n        A\n    }\n}\npub(crate) fn helper() {}\nmacro_rules! m { () => {} }\nunsafe impl Send for A {}\nfn run() {\n    impl_helper(x);\n}\n",
        );
        for kept in [
            "2\tpub struct A;",
            "3\timpl A {",
            "4\t    pub fn new() -> Self {",
            "9\tpub(crate) fn helper() {}",
            "10\tmacro_rules! m",
            "11\tunsafe impl Send for A {}",
            "12\tfn run() {",
        ] {
            assert!(out.contains(kept), "missing {kept:?} in {out}");
        }
        assert!(!out.contains("let x = 1"), "{out}");
        assert!(!out.contains("use std::io"), "{out}");
        assert!(!out.contains("impl_helper"), "{out}");
    }

    #[test]
    fn js_go_c_and_shell_keep_their_definitions() {
        let js = outline(
            "a.ts",
            "export function f(a: number) {\n  const inner = a;\n  let more = 1;\n  return a;\n}\nexport default class C {}\nconst K = 1;\n",
        );
        assert!(
            js.contains("1\texport function f(a: number) {")
                && js.contains("6\texport default class C {}")
                && js.contains("7\tconst K = 1;"),
            "{js}"
        );
        assert!(
            !js.contains("return a") && !js.contains("inner") && !js.contains("more"),
            "{js}"
        );
        let go = outline(
            "a.go",
            "package x\nfunc Run(n int) error {\n\treturn nil\n}\ntype T struct{}\n",
        );
        assert!(
            go.contains("2\tfunc Run(n int) error {") && go.contains("5\ttype T struct{}"),
            "{go}"
        );
        assert!(!go.contains("return nil"), "{go}");
        let c = outline(
            "a.c",
            "#include <x.h>\nstatic int add(int a, int b) {\n    return a + b;\n}\nint add(int, int);\nstruct P { int x; };\n",
        );
        assert!(
            c.contains("2\tstatic int add(int a, int b) {") && c.contains("6\tstruct P"),
            "{c}"
        );
        assert!(
            !c.contains("return a + b") && !c.contains("int add(int, int);"),
            "{c}"
        );
        // A header's signatures are its prototypes.
        let h = outline(
            "a.h",
            "#include <x.h>\nint add(int a, int b);\nextern int counter;\n",
        );
        assert!(h.contains("2\tint add(int a, int b);"), "{h}");
        assert!(!h.contains("counter") && !h.contains("#include"), "{h}");
        let sh = outline(
            "run.sh",
            "#!/bin/sh\nsetup() {\n  echo hi\n}\nfunction main {\n  setup\n}\n",
        );
        assert!(
            sh.contains("2\tsetup() {") && sh.contains("5\tfunction main {"),
            "{sh}"
        );
        assert!(!sh.contains("echo hi"), "{sh}");
    }

    #[test]
    fn documents_and_data_files_show_headings_keys_and_sizes() {
        let md = outline(
            "README.md",
            "# Title\ntext\n## Usage\n```sh\n# a shell comment\n```\nmore\n### Notes\n",
        );
        assert!(
            md.contains("1\t# Title\n3\t## Usage\n8\t### Notes\n"),
            "{md}"
        );
        assert!(
            !md.contains("text") && !md.contains("shell comment"),
            "{md}"
        );
        let json = outline(
            "d.json",
            r#"{"airports": [1, 2, 3], "name": "x", "limits": {"a": 1}}"#,
        );
        assert!(
            json.contains("airports: array[3]")
                && json.contains("name: string")
                && json.contains("limits: object{1 keys}"),
            "{json}"
        );
        assert!(!json.contains("\"x\""), "{json}");
        let rows = outline("d.json", r#"[{"id": 1, "w": 2}, {"id": 2, "w": 3}]"#);
        assert!(
            rows.contains("array of 2") && rows.contains("keys: id, w"),
            "{rows}"
        );
        let yaml = outline("c.yaml", "db:\n  host: x\nport: 5\n# note\n");
        assert!(
            yaml.contains("1\tdb:\n3\tport: 5\n") && !yaml.contains("host"),
            "{yaml}"
        );
        let toml = outline(
            "c.toml",
            "name = \"x\"\n[server]\nport = 1\n[[bin]]\npath = \"a\"\n",
        );
        assert!(
            toml.contains("1\tname = \"x\"\n2\t[server]\n4\t[[bin]]\n"),
            "{toml}"
        );
        assert!(!toml.contains("port") && !toml.contains("path"), "{toml}");
        let csv = outline("t.csv", "id,name\n1,a\n2,b\n");
        assert!(
            csv.contains("1\tid,name\n(2 data rows)") && !csv.contains("1,a"),
            "{csv}"
        );
        let other = outline("notes.txt", "secret plan\n");
        assert!(
            other.ends_with("1 lines, 12 bytes\n") && !other.contains("secret plan"),
            "{other}"
        );
    }

    #[test]
    fn an_outline_stays_under_tool_memory_s_threshold() {
        let text: String = (0..2000)
            .map(|i| format!("def f{i}(a, b, c):\n    pass\n"))
            .collect();
        let out = outline("many.py", &text);
        assert!(out.len() <= OUTLINE_BYTES + 64, "{} bytes", out.len());
        assert!(out.contains("1\tdef f0(a, b, c):"), "{}", &out[..200]);
        assert!(
            out.trim_end().ends_with("more lines)"),
            "{}",
            &out[out.len() - 80..]
        );
        // The outline is a prefix: kept lines plus the cut count make 2000.
        let kept = out.lines().filter(|l| l.contains("\tdef f")).count();
        let cut: usize = out
            .rsplit("outline cut: ")
            .next()
            .and_then(|s| s.split(' ').next())
            .and_then(|n| n.parse().ok())
            .expect("cut count");
        assert_eq!(kept + cut, 2000, "{kept} kept, {cut} cut");
        assert!(out.contains(&format!("{}\tdef f{}(a, b, c):", 2 * kept - 1, kept - 1)));

        // A long line that no longer fits must not let later short ones in.
        let long = "x".repeat(190);
        let mixed: String = (0..400)
            .map(|i| format!("def {}{i}():\n", if i % 2 == 0 { &long[..] } else { "s" }))
            .collect();
        let mixed = outline("mixed.py", &mixed);
        let numbers: Vec<usize> = mixed
            .lines()
            .filter_map(|l| l.split_once("\tdef ")?.0.parse().ok())
            .collect();
        assert!(
            numbers.len() < 400 && mixed.contains("outline cut:"),
            "{mixed}"
        );
        assert_eq!(numbers, (1..=numbers.len()).collect::<Vec<_>>(), "{mixed}");
    }
}
