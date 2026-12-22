//! The platform layer: everything that is about talking to the machine rather
//! than about what a launcher does.
//!
//! - **Foundation**: raw x86_64 Linux syscalls (syscall), the minimal error type
//!   (error), fixed-capacity collections standing in for Vec and String (arena),
//!   a mapping of its own for the large ones (paged), filesystem helpers (fs),
//!   environment access (env), and the monotonic clock (time).
//! - **Event loop**: an io_uring instance with mapped submission and completion
//!   rings (uring).
//! - **Wayland**: the wire codec (wire), the connection (conn), and the
//!   hand-transcribed protocol constants (protocol).
//! - **Input**: keyboard translation via libxkbcommon (xkb).
//! - **Font**: FreeType rasterization (freetype).
//!
//! A module here may use core and other platform modules, never the app above
//! it. The test at the bottom checks this.
//!
//! The binary is no_std, so this layer includes what std would provide.

pub(crate) mod arena;
pub(crate) mod bytes;
pub(crate) mod conn;
pub(crate) mod env;
pub(crate) mod error;
pub(crate) mod freetype;
pub(crate) mod fs;
pub(crate) mod paged;
pub(crate) mod protocol;
pub(crate) mod syscall;
pub(crate) mod time;
pub(crate) mod uring;
pub(crate) mod wire;
pub(crate) mod xkb;

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// Every Rust source under a directory.
    fn sources(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).expect("read the directory") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                found.extend(sources(&path));
            } else if path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
        found
    }

    /// The name a path starts with, up to its first separator.
    fn first_name(path: &str) -> &str {
        let path = path.trim_start();
        let end = path.find(|c: char| !c.is_alphanumeric() && c != '_');
        &path[..end.unwrap_or(path.len())]
    }

    /// The names that follow crate::, one for a plain path and one for each
    /// entry of a braced group.
    fn names_after_crate(rest: &str) -> Vec<&str> {
        let Some(group) = rest.strip_prefix('{') else {
            return vec![first_name(rest)];
        };
        let mut names = Vec::new();
        let (mut depth, mut start) = (0, 0);
        for (i, c) in group.char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth > 0 => depth -= 1,
                ',' | '}' if depth == 0 => {
                    names.push(first_name(&group[start..i]));
                    start = i + 1;
                    if c == '}' {
                        break;
                    }
                }
                _ => {}
            }
        }
        // A trailing comma leaves an empty entry.
        names.retain(|name| !name.is_empty());
        names
    }

    /// What a source names outside the platform layer, with the line it is on.
    /// The tests at the bottom of a file may build a fixture out of the app, and
    /// comments may name anything, so both are left out.
    fn outside_names(source: &str) -> Vec<(usize, String)> {
        let code = source.split("#[cfg(test)]\nmod tests {").next();
        let code: Vec<&str> = code
            .unwrap_or_default()
            .lines()
            .map(|line| match line.trim_start().starts_with("//") {
                true => "",
                false => line,
            })
            .collect();
        let code = code.join("\n");
        let line_of = |at: usize| code[..at].matches('\n').count() + 1;

        let mut found = Vec::new();
        // The code spells paths from the crate root, and super:: could climb out
        // of the layer unseen.
        for (at, _) in code.match_indices("super::") {
            found.push((line_of(at), "super".to_string()));
        }
        for (at, root) in code.match_indices("crate::") {
            for name in names_after_crate(&code[at + root.len()..]) {
                if name != "platform" {
                    found.push((line_of(at), format!("crate::{name}")));
                }
            }
        }
        found
    }

    /// A platform module may name only crate::platform::*, never crate::app,
    /// crate::client, crate::desktop, or anything else above it. Rust checks no
    /// such direction inside one crate, so this walks the sources and does.
    #[test]
    fn platform_only_depends_on_itself() {
        let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/platform"));
        let sources = sources(dir);
        assert!(!sources.is_empty(), "no sources under {}", dir.display());
        let mut offenders = Vec::new();
        for path in sources {
            let source = std::fs::read_to_string(&path).expect("read platform source");
            for (line, name) in outside_names(&source) {
                offenders.push(format!("{}:{line}: {name}", path.display()));
            }
        }
        assert!(
            offenders.is_empty(),
            "platform modules must not reach outside the layer:\n{}",
            offenders.join("\n")
        );
    }

    /// The ways a module can name the app, each of which the check has to see.
    #[test]
    fn the_boundary_check_sees_every_way_out() {
        let names = |source: &str| -> Vec<String> {
            outside_names(source).into_iter().map(|(_, n)| n).collect()
        };
        assert_eq!(names("use crate::app::run;"), ["crate::app"]);
        assert_eq!(
            names("use crate::{\n    platform::{fs, env},\n    app,\n    ui::Theme,\n};"),
            ["crate::app", "crate::ui"]
        );
        assert_eq!(names("use super::super::app;"), ["super", "super"]);
        // A test-only helper above the tests does not end the check.
        assert_eq!(
            outside_names("#[cfg(test)]\nfn pair() {}\nfn f() { crate::ui::draw() }"),
            [(3, "crate::ui".to_string())]
        );

        assert!(names("use crate::platform::{fs, env};\n// see crate::app").is_empty());
        assert!(names("#[cfg(test)]\nmod tests {\n    use crate::app;\n}").is_empty());
    }
}
