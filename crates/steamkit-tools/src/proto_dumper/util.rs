//! Literal formatting helpers.

use std::collections::HashSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Formats a string as a protobuf string literal.
///
/// Uses the short escapes for control characters, `\\` and `\"`, and a three
/// digit octal escape for anything else below `0x20` and for `0x7F`.
pub fn to_literal(input: &str) -> String {
    let mut literal = String::with_capacity(input.len() + 2);
    literal.push('"');

    for character in input.chars() {
        match character {
            '\u{7}' => literal.push_str("\\a"),
            '\u{8}' => literal.push_str("\\b"),
            '\u{c}' => literal.push_str("\\f"),
            '\n' => literal.push_str("\\n"),
            '\r' => literal.push_str("\\r"),
            '\t' => literal.push_str("\\t"),
            '\u{b}' => literal.push_str("\\v"),
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            _ if (character as u32) < 0x20 || character as u32 == 0x7F => {
                append_octal(&mut literal, character as u32);
            }
            _ => literal.push(character),
        }
    }

    literal.push('"');
    literal
}

/// Formats a byte slice as a protobuf bytes literal.
pub fn to_literal_bytes(input: &[u8]) -> String {
    let mut literal = String::with_capacity(input.len() + 2);
    literal.push('"');

    for byte in input {
        if *byte == b'\\' || *byte == b'"' {
            literal.push('\\');
            literal.push(*byte as char);
        } else if *byte < 0x20 || *byte >= 0x7F {
            append_octal(&mut literal, *byte as u32);
        } else {
            literal.push(*byte as char);
        }
    }

    literal.push('"');
    literal
}

/// Formats a double as a protobuf literal.
pub fn to_literal_double(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_owned();
    }

    if value.is_nan() {
        return "nan".to_owned();
    }

    format!("{value}")
}

/// Formats a float as a protobuf literal.
pub fn to_literal_float(value: f32) -> String {
    if !value.is_finite() {
        return to_literal_double(f64::from(value));
    }

    format!("{value}")
}

/// Appends a three digit octal escape.
fn append_octal(literal: &mut String, value: u32) {
    literal.push('\\');
    literal.push_str(&format!("{value:03o}"));
}

/// An ordered list of option key/value pairs.
#[derive(Clone, Debug, Default)]
pub struct OptionList {
    entries: Vec<(String, String)>,
}

impl OptionList {
    /// Creates an empty list.
    pub fn new() -> Self {
        OptionList {
            entries: Vec::new(),
        }
    }

    /// Appends an option.
    pub fn add(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.entries.push((key.into(), value.into()));
    }

    /// Appends every option of another list.
    pub fn extend(&mut self, other: OptionList) {
        self.entries.extend(other.entries);
    }

    /// The number of options in the list.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the list holds no options.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over the options in the order they were added.
    pub fn iter(&self) -> impl Iterator<Item = &(String, String)> {
        self.entries.iter()
    }
}

/// True when `name` is a single protobuf identifier (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(character) if character == '_' || character.is_ascii_alphabetic())
        && chars.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

/// True when `name` is a non-empty dot-separated list of protobuf
/// identifiers, such as a package name (`a.b.c`); a leading dot is not
/// allowed.
pub fn is_valid_dotted_name(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(is_valid_identifier)
}

/// True when `name` is a possibly dotted, possibly leading-dot protobuf
/// qualified name such as `.steam.messages.Foo`.
pub fn is_valid_qualified_name(name: &str) -> bool {
    is_valid_dotted_name(name.strip_prefix('.').unwrap_or(name))
}

/// True when `path` is a relative import path without traversal or syntax
/// characters.
pub fn is_valid_import_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.starts_with('\\') {
        return false;
    }

    if path.bytes().any(|byte| byte < 0x20 || byte == 0x7F) {
        return false;
    }

    if path
        .chars()
        .any(|character| matches!(character, '\\' | '"' | '{' | '}' | ';' | ':'))
    {
        return false;
    }

    path.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// True when `input` is a safe numeric/bool/enum default literal: only ASCII
/// alphanumerics and `+`, `-`, `.` are allowed, so it cannot end the option
/// list or start a new declaration.
pub fn is_valid_numeric_literal(input: &str) -> bool {
    !input.is_empty()
        && input
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

/// True when `input` is a well-formed C-escaped protobuf bytes literal body:
/// no unescaped quote or control character, and no dangling or invalid escape.
pub fn is_valid_escaped_bytes_literal(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut index = 0usize;

    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\\' {
            index += 1;
            let Some(&escape) = bytes.get(index) else {
                return false;
            };

            match escape {
                b'a' | b'b' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\' | b'\'' | b'"' | b'?' => {}
                b'x' | b'X' => {
                    index += 1;
                    let start = index;
                    while index < bytes.len() && bytes[index].is_ascii_hexdigit() {
                        index += 1;
                    }
                    if index == start {
                        return false;
                    }
                    continue;
                }
                b'0'..=b'7' => {
                    let mut digits = 1usize;
                    while digits < 3
                        && matches!(bytes.get(index + 1), Some(next) if (b'0'..=b'7').contains(next))
                    {
                        index += 1;
                        digits += 1;
                    }
                }
                _ => return false,
            }
        } else if byte == b'"' || byte < 0x20 || byte == 0x7F {
            return false;
        }

        index += 1;
    }

    true
}

/// True when `component` is a safe single output path component: non-empty,
/// ASCII `[A-Za-z0-9_.-]` only, no trailing dot, and not a Windows device name.
fn is_safe_output_component(component: &str) -> bool {
    if component.is_empty() || component == "." || component == ".." {
        return false;
    }

    if !component
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return false;
    }

    // Windows strips trailing dots, which would alias another output file.
    if component.ends_with('.') {
        return false;
    }

    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));

    !reserved
}

/// True when `name` is a safe relative output path (see [`safe_output_path`]).
pub fn is_safe_output_name(name: &str) -> bool {
    safe_output_path(Path::new(""), name).is_some()
}

/// Joins an untrusted descriptor name onto `output_dir`, returning `None` when
/// the name is not a safe relative path.
///
/// Both `/` and `\` are accepted as separators and normalised to native path
/// components. Every component must be a plain ASCII name; absolute paths,
/// drive prefixes, `.`/`..`, alternate data streams, control characters,
/// Unicode, Windows device names and trailing dots are rejected.
pub fn safe_output_path(output_dir: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.starts_with('/') || name.starts_with('\\') {
        return None;
    }

    let mut path = output_dir.to_path_buf();
    for component in name.split(['/', '\\']) {
        if !is_safe_output_component(component) {
            return None;
        }
        path.push(component);
    }

    Some(path)
}

/// An error returned when a dumped file cannot be written safely.
#[derive(Debug)]
pub enum OutputWriteError {
    /// The descriptor name is not a safe relative output path.
    UnsafeName,
    /// Another descriptor already wrote to the same output path.
    Collision,
    /// Creating the parent directories or writing the file failed.
    Io {
        /// The output path that was being written.
        path: PathBuf,
        /// The underlying I/O error.
        error: std::io::Error,
    },
}

impl fmt::Display for OutputWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OutputWriteError::UnsafeName => formatter.write_str("unsafe output path"),
            OutputWriteError::Collision => {
                formatter.write_str("output path collides with an earlier descriptor")
            }
            OutputWriteError::Io { path, error } => {
                write!(formatter, "{}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for OutputWriteError {}

/// Writes dumped files below an output directory.
///
/// The names come from untrusted descriptors, so every write validates the
/// path, keeps it inside the output directory and refuses to overwrite the
/// output of an earlier descriptor (paths compare case-insensitively).
#[derive(Debug)]
pub struct OutputWriter {
    output_dir: PathBuf,
    written: HashSet<String>,
}

impl OutputWriter {
    /// Creates a writer for `output_dir`; the directory is created on first write.
    pub fn new(output_dir: PathBuf) -> Self {
        OutputWriter {
            output_dir,
            written: HashSet::new(),
        }
    }

    /// Returns the display path for `name`, or `None` when the name is unsafe.
    pub fn resolve(&self, name: &str) -> Option<PathBuf> {
        safe_output_path(&self.output_dir, name)
    }

    /// Writes `bytes` to the file named `name` below the output directory.
    pub fn write(&mut self, name: &str, bytes: &[u8]) -> Result<PathBuf, OutputWriteError> {
        let relative = safe_output_path(Path::new(""), name).ok_or(OutputWriteError::UnsafeName)?;
        let key = relative
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();

        if self.written.contains(&key) {
            return Err(OutputWriteError::Collision);
        }

        let destination = prepare_output_file(&self.output_dir, &relative).map_err(|error| {
            OutputWriteError::Io {
                path: self.output_dir.join(&relative),
                error,
            }
        })?;

        std::fs::write(&destination, bytes).map_err(|error| OutputWriteError::Io {
            path: destination.clone(),
            error,
        })?;

        self.written.insert(key);
        Ok(self.output_dir.join(relative))
    }
}

/// Resolves a validated relative path below `output_dir`, creating missing
/// parent directories while refusing to traverse symlinks or leave the
/// canonicalised output directory.
fn prepare_output_file(output_dir: &Path, relative: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(output_dir)?;
    let root = std::fs::canonicalize(output_dir)?;

    let file_name = relative.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing output file name")
    })?;

    let mut current = root.clone();
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            let Component::Normal(part) = component else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unsafe output path component",
                ));
            };

            current.push(part);
            match std::fs::symlink_metadata(&current) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "refusing to follow a symlink in the output path",
                        ));
                    }
                    if !metadata.is_dir() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "output path parent is not a directory",
                        ));
                    }
                    current = std::fs::canonicalize(&current)?;
                    if !current.starts_with(&root) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "output path escapes the output directory",
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&current)?;
                    current = std::fs::canonicalize(&current)?;
                    if !current.starts_with(&root) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "output path escapes the output directory",
                        ));
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    let destination = current.join(file_name);
    match std::fs::symlink_metadata(&destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || metadata.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "refusing to overwrite a symlink or directory",
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    if !destination.starts_with(&root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "output path escapes the output directory",
        ));
    }

    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_output_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "steamkit-proto-dumper-test-{}-{}-{name}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn identifiers_accept_proto_grammar_only() {
        for valid in ["foo", "_bar", "a1", "steam_messages"] {
            assert!(is_valid_identifier(valid), "{valid}");
        }
        for invalid in ["", "1abc", "a-b", "a.b", "foo bar", "a\nb", "a}", "é"] {
            assert!(!is_valid_identifier(invalid), "{invalid:?}");
        }

        for valid in ["foo", "a.b.c", "steam.messages.Foo_1"] {
            assert!(is_valid_dotted_name(valid), "{valid}");
        }
        for invalid in [
            "", ".", "..", ".foo", ".foo.bar", "foo.", "foo..bar", "foo;bar", "foo bar", "1foo.bar",
        ] {
            assert!(!is_valid_dotted_name(invalid), "{invalid:?}");
        }

        for valid in ["foo", "foo.bar", ".foo.bar", "steam.messages.Foo_1"] {
            assert!(is_valid_qualified_name(valid), "{valid}");
        }
        for invalid in [
            "",
            ".",
            "..",
            ".foo.",
            "foo..bar",
            "foo.",
            "foo;bar",
            "foo bar",
            ".foo; import \"x\";",
            "a/b",
        ] {
            assert!(!is_valid_qualified_name(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn literal_validators_reject_injection() {
        for valid in [
            "google/protobuf/descriptor.proto",
            "steamclient/steammessages_clientserver.proto",
            "steammessages_base.proto",
        ] {
            assert!(is_valid_import_path(valid), "{valid}");
        }
        for invalid in [
            "",
            "/abs.proto",
            "\\abs.proto",
            "../evil.proto",
            "a/../b.proto",
            "a\\b.proto",
            "a//b.proto",
            "a/./b.proto",
            "a\"b.proto",
            "a\nb.proto",
            "a;b.proto",
            "a{b}.proto",
            "C:/evil.proto",
        ] {
            assert!(!is_valid_import_path(invalid), "{invalid:?}");
        }

        for valid in [
            "0", "-1", "+2.5", "1e-9", "inf", "-inf", "nan", "true", "false", "FOO",
        ] {
            assert!(is_valid_numeric_literal(valid), "{valid}");
        }
        for invalid in ["", "0; }", "1 2", "1\"; import \"x\";", "1\n2", "1]", "(x)"] {
            assert!(!is_valid_numeric_literal(invalid), "{invalid:?}");
        }

        for valid in [
            "",
            "hello",
            "\\001\\002",
            "\\n\\r\\t",
            "\\x41",
            "a\\\"b",
            "\\\\",
        ] {
            assert!(is_valid_escaped_bytes_literal(valid), "{valid:?}");
        }
        for invalid in ["\"", "a\"b", "abc\\", "\\", "\\q", "\\x", "a\nb", "a\u{0}b"] {
            assert!(!is_valid_escaped_bytes_literal(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn safe_output_path_rejects_traversal_and_unsafe_names() {
        let root = Path::new("out");
        for unsafe_name in [
            "",
            "../../evil.proto",
            "a/../../evil.proto",
            "a/../b.proto",
            "a\\..\\b.proto",
            "/etc/evil.proto",
            "\\evil.proto",
            "C:\\evil.proto",
            "C:/evil.proto",
            "C:evil.proto",
            "./a.proto",
            "a/./b.proto",
            "a//b.proto",
            "a/",
            "evil\0.proto",
            "evil\n.proto",
            "evil\u{1b}.proto",
            "é.proto",
            "evil.proto.",
            "evil .proto",
            "file.proto:stream",
            "CON.proto",
            "con.proto",
            "NUL",
            "aux.foo.proto",
            "COM1.proto",
            "LPT9.foo.proto",
        ] {
            assert!(
                safe_output_path(root, unsafe_name).is_none(),
                "{unsafe_name:?}"
            );
        }
    }

    #[test]
    fn safe_output_path_keeps_normal_names() {
        assert_eq!(
            safe_output_path(Path::new("out"), "steammessages_base.proto"),
            Some(PathBuf::from("out").join("steammessages_base.proto"))
        );
        assert_eq!(
            safe_output_path(
                Path::new("out"),
                "steamclient/steammessages_clientserver.proto"
            ),
            Some(
                PathBuf::from("out")
                    .join("steamclient")
                    .join("steammessages_clientserver.proto")
            )
        );
        assert_eq!(
            safe_output_path(Path::new("out"), "steamclient\\messages.proto"),
            Some(
                PathBuf::from("out")
                    .join("steamclient")
                    .join("messages.proto")
            )
        );
        assert_eq!(
            safe_output_path(
                Path::new("out"),
                "steammessages_unified_base.steamworkssdk.proto"
            ),
            Some(PathBuf::from("out").join("steammessages_unified_base.steamworkssdk.proto"))
        );
        assert!(safe_output_path(Path::new("out"), "foo..bar.proto").is_some());
        assert!(is_safe_output_name("google/protobuf/descriptor.proto"));
        assert!(!is_safe_output_name("google/../descriptor.proto"));
    }

    #[test]
    fn output_writer_contains_files_and_rejects_traversal() {
        let base = temp_output_dir("writer");
        let output = base.join("out");
        let mut writer = OutputWriter::new(output.clone());

        assert!(matches!(
            writer.write("../../evil.proto", b"evil"),
            Err(OutputWriteError::UnsafeName)
        ));
        assert!(matches!(
            writer.write("C:\\evil.proto", b"evil"),
            Err(OutputWriteError::UnsafeName)
        ));
        assert!(!base.join("evil.proto").exists());

        let written = writer
            .write("sub/dir/good.proto", b"syntax = \"proto3\";\n")
            .expect("write");
        assert_eq!(written, output.join("sub").join("dir").join("good.proto"));
        let root = std::fs::canonicalize(&output).expect("canonicalize output");
        let resolved = std::fs::canonicalize(&written).expect("canonicalize written");
        assert!(resolved.starts_with(&root));
        assert_eq!(
            std::fs::read(output.join("sub").join("dir").join("good.proto")).unwrap(),
            b"syntax = \"proto3\";\n"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn output_writer_rejects_colliding_paths() {
        let base = temp_output_dir("collision");
        let output = base.join("out");
        let mut writer = OutputWriter::new(output.clone());

        writer.write("a/b.proto", b"first").expect("first write");
        assert!(matches!(
            writer.write("a\\b.proto", b"second"),
            Err(OutputWriteError::Collision)
        ));
        assert!(matches!(
            writer.write("A/B.PROTO", b"third"),
            Err(OutputWriteError::Collision)
        ));
        assert_eq!(
            std::fs::read(output.join("a").join("b.proto")).unwrap(),
            b"first"
        );

        writer.write("Foo.proto", b"one").expect("Foo write");
        assert!(matches!(
            writer.write("foo.proto", b"two"),
            Err(OutputWriteError::Collision)
        ));
        assert_eq!(std::fs::read(output.join("Foo.proto")).unwrap(), b"one");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn output_writer_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let base = temp_output_dir("symlink");
        let output = base.join("out");
        let outside = base.join("outside");
        std::fs::create_dir_all(&output).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, output.join("escape")).unwrap();

        let mut writer = OutputWriter::new(output.clone());
        assert!(writer.write("escape/evil.proto", b"evil").is_err());
        assert!(!outside.join("evil.proto").exists());

        let target = base.join("target.proto");
        std::fs::write(&target, b"original").unwrap();
        symlink(&target, output.join("link.proto")).unwrap();
        assert!(writer.write("link.proto", b"overwritten").is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"original");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn output_writer_rejects_a_directory_at_the_destination() {
        let base = temp_output_dir("destination");
        let output = base.join("out");
        std::fs::create_dir_all(output.join("taken.proto")).unwrap();

        let mut writer = OutputWriter::new(output.clone());
        match writer.write("taken.proto", b"data") {
            Err(OutputWriteError::Io { error, .. }) => {
                assert_eq!(std::io::ErrorKind::PermissionDenied, error.kind())
            }
            other => panic!("a directory at the destination must be rejected, got: {other:?}"),
        }
        assert!(output.join("taken.proto").is_dir());

        std::fs::write(output.join("existing.proto"), b"old").unwrap();
        let written = writer
            .write("existing.proto", b"new")
            .expect("a regular file at the destination is overwritten");
        assert_eq!(output.join("existing.proto"), written);
        assert_eq!(std::fs::read(&written).unwrap(), b"new");

        let _ = std::fs::remove_dir_all(&base);
    }
}
