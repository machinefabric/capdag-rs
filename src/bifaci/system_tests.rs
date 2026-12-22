use super::*;

/// This test program, a real Linux program, with every need of `from` renamed
/// to `to` (of the same length): what one linked against another glibc is.
#[cfg(target_os = "linux")]
pub(crate) fn program_needing(from: &str, to: &str) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let mut bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let (from, to) = (format!("{from}\0"), format!("{to}\0"));
    let places: Vec<usize> =
        bytes.windows(from.len()).enumerate().filter(|(_, window)| *window == from.as_bytes()).map(|(at, _)| at).collect();
    assert!(!places.is_empty(), "this program names no {from:?}");
    for at in places {
        bytes[at..at + to.len()].copy_from_slice(to.as_bytes());
    }
    bytes
}

// TEST8571: what a program needs is read from its file and those of the
// libraries beside it, with nothing started: one that asks for a newer glibc
// than the system has, itself or through a library, is refused naming both,
// one for another architecture is refused naming both, and a script, or a file
// on a system that is not Linux, says nothing.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn test8571_what_a_program_needs_is_read_without_starting_it() {
    let dir = tempfile::tempdir().unwrap();
    let entry = dir.path().join("cart");
    let here = HostSystem::current();
    let refused = |host: &HostSystem| host.refuses("cart", "1.0.0", dir.path(), &entry);

    std::fs::copy(std::env::current_exe().unwrap(), &entry).unwrap();
    assert_eq!(refused(&here), None, "this system runs this program");
    let old = HostSystem { glibc: Some(GlibcVersion::new(2, 1)), ..here.clone() };
    let said = refused(&old).expect("glibc 2.1 is older than any this program was linked against");
    assert!(said.starts_with("cart 1.0.0 needs glibc 2.") && said.contains("or later, and this system has 2.1"), "{said}");

    std::fs::write(dir.path().join("libcarried.so"), program_needing("GLIBC_2.2.5", "GLIBC_9.2.5")).unwrap();
    let said = refused(&here).expect("a library beside it needs glibc 9.2.5");
    assert!(said.starts_with("cart 1.0.0 needs glibc 9.2.5 or later, and this system has "), "{said}");
    std::fs::remove_file(dir.path().join("libcarried.so")).unwrap();

    let other = if here.platform == "linux-arm64" { "x86_64" } else { "arm64" };
    let elsewhere = HostSystem { platform: format!("linux-{other}"), ..here.clone() };
    let said = refused(&elsewhere).expect("a program for another architecture");
    assert!(said.contains("is a program for ") && said.contains(&format!("this system is {other}")), "{said}");
    assert_eq!(refused(&HostSystem { platform: "darwin-arm64".into(), glibc: None }), None);

    std::fs::write(&entry, "#!/bin/sh\n").unwrap();
    assert_eq!(refused(&old), None, "a script asks for no glibc");
}
