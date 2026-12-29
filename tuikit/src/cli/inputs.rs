//! What a run is given: files, directories, globs, stdin, a live source.

use std::path::{Path, PathBuf};

use super::error::{unreadable, CliError, CliResult};
use super::inspect::Inspection;
use super::line::FileKind;
use super::names;
use capdag::fabric::registry::FabricRegistry;
use capdag::MediaUrn;

/// Files a directory's listing leaves out beside hidden ones: what a desktop
/// writes into a folder it shows, which nobody gave as content.
const SKIP_FILES: &[&str] = &["Thumbs.db"];

/// A path as given: a file, a directory (its files, not hidden ones and not
/// those of its subdirectories), or a glob. Each given path must name
/// something. Which of a directory's files a run takes is the run's to say:
/// a file no input of its machine takes is refused by name, never left out
/// by its extension.
pub fn expand(given: &str) -> CliResult<Vec<PathBuf>> {
    let path = PathBuf::from(given);
    if given.contains('*') || given.contains('?') {
        let pattern = glob::glob(given).map_err(|e| {
            CliError::usage(format!("'{given}' is not a valid glob pattern"))
                .context(e.to_string())
                .hint("give the files by name, or a pattern such as '*.pdf'")
        })?;
        let mut files: Vec<PathBuf> = pattern.filter_map(Result::ok).filter(|p| p.is_file()).collect();
        if files.is_empty() {
            return Err(CliError::usage(format!("no file matches '{given}'"))
                .hint("check the pattern, or give the files by name"));
        }
        files.sort();
        return Ok(files);
    }
    if path.is_dir() {
        let entries = std::fs::read_dir(&path).map_err(|e| {
            unreadable(format!("the directory '{given}' could not be read"), &path, &e)
        })?;
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|p| is_content_file(p))
            .collect();
        if files.is_empty() {
            return Err(CliError::usage(format!("the directory '{given}' holds no input files"))
                .context(format!(
                    "a directory's listing leaves out its subdirectories, hidden files and {}",
                    SKIP_FILES.join(", ")
                ))
                .hint("give the files by name, or the subdirectory that holds them"));
        }
        files.sort();
        return Ok(files);
    }
    if path.is_file() {
        return Ok(vec![path]);
    }
    Err(CliError::usage(format!("'{given}' does not exist"))
        .hint("check the path; inputs are files, directories or globs"))
}

fn is_content_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    !name.starts_with('.') && !SKIP_FILES.contains(&name) && !path.is_dir()
}

/// Read a file the run is given.
pub fn read(path: &Path) -> CliResult<Vec<u8>> {
    std::fs::read(path).map_err(|e| {
        unreadable(format!("'{}' could not be read", path.display()), path, &e)
    })
}

/// Read a value given as `@<path>` (the file's bytes) or as itself.
pub fn value(flag: &str, name: &str, given: &str) -> CliResult<Vec<u8>> {
    match given.strip_prefix('@') {
        Some(path) => std::fs::read(path).map_err(|e| {
            unreadable(format!("{flag} {name}: '{path}' could not be read"), Path::new(path), &e)
        }),
        None => Ok(given.as_bytes().to_vec()),
    }
}

/// `name=value`, as `--input` and `--arg` take it.
pub fn pair<'a>(flag: &str, given: &'a str) -> CliResult<(&'a str, &'a str)> {
    match given.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name, value)),
        // A file given where a name goes: it is given by position, or by name
        // with `@` before it.
        _ if !given.contains('=') && Path::new(given).exists() => {
            Err(CliError::usage(format!("{flag} '{given}' is not <name>=<value>"))
                .context(format!("{given} is a file: {flag} names the input it goes to, and @ reads a file"))
                .hint(format!("give it by position, or by name: {flag} <name>=@{given}")))
        }
        _ => Err(CliError::usage(format!("{flag} '{given}' is not <name>=<value>"))
            .hint(format!("for example: {flag} doc=@report.pdf"))),
    }
}

/// The media a file is, by the one detection the desktop clients run: the
/// file media types its extension names, decided by its content and by the
/// cartridges that inspect it ([`Inspection`]). A file the fabric cannot
/// identify is an error naming it, never the bare `media:`, which would plan
/// into a dead end or merge files of different types.
pub async fn detect(file: &Path, inspection: &Inspection<'_>) -> CliResult<MediaUrn> {
    let found = inspection.detect(file).await?;
    MediaUrn::from_string(found.primary()).map_err(|e| {
        CliError::failed(format!("'{}' was detected as an invalid media type", file.display()))
            .context(e.to_string())
            .ours()
    })
}

/// Why `file`'s media could not be detected, as a person is told it.
/// `starting`: a cartridge that inspects it was still starting when asked.
/// `kinds`: the kinds it could be, when it could be two.
pub fn detection_failure(file: &Path, error: capdag::InputResolverError, starting: bool, kinds: &[FileKind]) -> CliError {
    let say_what_it_is = format!("say what it is: capdag run - --from <type> … < {}, or --input <name>=@<path>", file.display());
    let unknown = || CliError::failed(format!("capdag does not know what kind of file '{}' is", file.display()));
    match error {
        capdag::InputResolverError::UnknownExtension { extension, .. } => unknown()
            .context(format!("the fabric defines no media type for the extension .{extension}"))
            .hint("name its input explicitly with --input <name>=@<path>, or report the missing type"),
        capdag::InputResolverError::NoExtension(_) => unknown()
            .context("the file has no extension to detect its type from")
            .hint("give the file its usual extension, or --input <name>=@<path>"),
        capdag::InputResolverError::TwoKinds { proven, .. } => {
            let titles: Vec<&str> = kinds.iter().map(|kind| kind.title.as_str()).collect();
            let words: Vec<String> =
                kinds.iter().filter_map(|kind| Some(format!("{} ({})", kind.word.as_ref()?, kind.title))).collect();
            CliError::failed(format!("capdag cannot tell which kind of file '{}' is", file.display()))
                .context(format!(
                    "{} could be {}: {}, and no file is both",
                    file.display(),
                    titles.join(" or "),
                    if proven { "its bytes prove both" } else { "nothing in its bytes proves either" }
                ))
                .hint(if words.is_empty() { say_what_it_is } else { format!("{say_what_it_is}; <type> is {}", words.join(" or ")) })
        }
        not_inspected @ capdag::InputResolverError::NotInspected { .. } => {
            CliError::failed(not_inspected.to_string()).hint(match starting {
                true => "the machine may be busy: run the command again".to_string(),
                false => say_what_it_is,
            })
        }
        capdag::InputResolverError::FileTypesNotCached { reason, .. } => {
            CliError::failed(format!("the type of '{}' could not be detected", file.display()))
                .context(reason)
                .hint("connect, then run `capdag cache refresh`")
        }
        other => CliError::failed(format!("the type of '{}' could not be detected", file.display()))
            .context(other.to_string())
            .hint(say_what_it_is),
    }
}

/// A file's media, as a person names it.
pub fn describe(file: &Path, media: &MediaUrn, registry: &FabricRegistry) -> CliResult<String> {
    Ok(format!("{} ({})", file.display(), names::media(registry, media)?))
}

/// The name what is made of a file is named after: the file's name as given,
/// without its last extension, `report` for `report.pdf` and `Annual Report`
/// for `Annual Report.pdf`. A path with no file name to take is refused,
/// naming it.
pub fn stem(path: &Path) -> CliResult<String> {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).ok_or_else(|| {
        CliError::usage(format!("'{}' has no file name to name what is made of it", path.display()))
            .hint("give the file by a path that ends in its name")
    })
}

/// `--dev-bin`: a cartridge binary, or a directory of them.
pub fn dev_binaries(given: &[PathBuf]) -> CliResult<Vec<PathBuf>> {
    let mut out = Vec::new();
    for path in given {
        if path.is_file() {
            out.push(path.clone());
        } else if path.is_dir() {
            let entries = std::fs::read_dir(path).map_err(|e| {
                unreadable(format!("--dev-bin {}: the directory could not be read", path.display()), path, &e)
            })?;
            let found: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| is_executable(p))
                .collect();
            if found.is_empty() {
                return Err(CliError::usage(format!(
                    "--dev-bin {}: the directory holds no executable",
                    path.display()
                ))
                .hint("build the cartridge, then give the folder its executable is in"));
            }
            out.extend(found);
        } else {
            return Err(CliError::usage(format!("--dev-bin {}: no such file or directory", path.display()))
                .hint("check the path: give a built cartridge's executable, or a folder of them"));
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file() && path.metadata().map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

#[cfg(not(any(unix, windows)))]
fn is_executable(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST20115: an input that names nothing is a usage error naming it; a
    // directory lists its files, sorted, text files among them, and leaves out
    // hidden files, a desktop's thumbnail cache and its subdirectories.
    #[test]
    fn test20115_inputs_name_what_is_missing() {
        let error = expand("no/such/file.pdf").unwrap_err();
        assert_eq!(error.problem(), "'no/such/file.pdf' does not exist");
        assert_eq!(error.exit, super::super::error::Exit::Usage);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.pdf"), b"b").unwrap();
        std::fs::write(dir.path().join("a.pdf"), b"a").unwrap();
        std::fs::write(dir.path().join(".hidden"), b"h").unwrap();
        std::fs::write(dir.path().join("notes.md"), b"n").unwrap();
        std::fs::write(dir.path().join("abstract.txt"), b"t").unwrap();
        std::fs::write(dir.path().join("Thumbs.db"), b"t").unwrap();
        std::fs::create_dir(dir.path().join("earlier")).unwrap();
        std::fs::write(dir.path().join("earlier").join("c.pdf"), b"c").unwrap();
        let files = expand(dir.path().to_str().unwrap()).unwrap();
        let names: Vec<String> = files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["a.pdf", "abstract.txt", "b.pdf", "notes.md"]);
    }

    // TEST8569: what is made of a file is named after the file's name as
    // given, without its last extension, spaces and all; a path with no file
    // name to take is refused, naming it, rather than named something else.
    #[test]
    fn test8569_a_path_with_no_file_name_is_refused_naming_it() {
        assert_eq!(stem(Path::new("cvs/Annual Report.pdf")).unwrap(), "Annual Report");
        assert_eq!(stem(Path::new("report.txt")).unwrap(), "report");
        for given in ["/", "cvs/.."] {
            let error = stem(Path::new(given)).unwrap_err();
            assert_eq!(error.problem(), format!("'{given}' has no file name to name what is made of it"));
            assert_eq!(error.exit, super::super::error::Exit::Usage);
        }
    }

    // TEST8472: a file two kinds no file is at once stand for is said to be
    // one capdag cannot tell, naming both kinds by title, with how to say which it is
    // and the word for each kind that has one.
    #[test]
    fn test8472_a_file_of_two_kinds_is_said_naming_both() {
        let file = Path::new("main.ts");
        let error = detection_failure(
            file,
            capdag::InputResolverError::TwoKinds {
                path: file.to_path_buf(),
                first: "media:enc=utf8;ext=typescript".to_string(),
                second: "media:ext=ts;video".to_string(),
                proven: false,
            },
            false,
            &[
                FileKind { title: "TypeScript Source".into(), word: Some("mts".into()) },
                FileKind { title: "MPEG Transport Stream".into(), word: None },
            ],
        );
        assert_eq!(error.problem(), "capdag cannot tell which kind of file 'main.ts' is");
        assert_eq!(
            error.context(),
            ["main.ts could be TypeScript Source or MPEG Transport Stream: nothing in its bytes proves either, and no file is both"]
        );
        assert_eq!(
            error.hint(),
            Some("say what it is: capdag run - --from <type> … < main.ts, or --input <name>=@<path>; <type> is mts (TypeScript Source)")
        );
    }

    // TEST20257: a file that is not there is said by the name given, and what
    // an input is.
    #[test]
    fn test20257_a_file_that_is_not_there_says_to_check_its_path() {
        assert_eq!(
            expand("no/such/file.pdf").unwrap_err().render(&super::super::term::Style::plain()),
            "error: 'no/such/file.pdf' does not exist\n\
             hint: check the path; inputs are files, directories or globs\n"
        );
    }

    // TEST20258: a file no cartridge could inspect is asked about again while
    // a cartridge is still starting; otherwise the person says what it is.
    #[test]
    fn test20258_a_file_not_inspected_is_answered_by_why() {
        let error = || capdag::InputResolverError::NotInspected { path: "a.json".into(), failures: Vec::new() };
        let hint = |starting| detection_failure(Path::new("a.json"), error(), starting, &[]).hint().map(str::to_string);
        assert_eq!(hint(true).as_deref(), Some("the machine may be busy: run the command again"));
        assert_eq!(
            hint(false).as_deref(),
            Some("say what it is: capdag run - --from <type> … < a.json, or --input <name>=@<path>")
        );
    }
}
