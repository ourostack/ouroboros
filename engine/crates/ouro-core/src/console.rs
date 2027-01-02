//! Text another program printed. On Windows a program prints in the console's own character set
//! (its code page), which usually isn't UTF-8.

/// What `bytes` say: as UTF-8, or on Windows in the console's character set. `None` when neither
/// reads them.
pub fn read(bytes: &[u8]) -> Option<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        #[cfg(windows)]
        Err(_) => windows::read(bytes),
        #[cfg(not(windows))]
        Err(_) => None,
    }
}

/// [`read`], with U+FFFD for what neither reads.
pub fn read_lossy(bytes: &[u8]) -> String {
    read(bytes).unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
}

/// `bytes` that start wherever a limit fell, without what is left of a UTF-8 letter cut there.
/// Read as it is, that leftover would become some other letter.
pub fn after_cut(bytes: &[u8]) -> &[u8] {
    let left = bytes.iter().take(3).take_while(|b| **b & 0xC0 == 0x80);
    &bytes[left.count()..]
}

/// `bytes` that end wherever a limit fell, without the start of a UTF-8 letter cut there.
pub fn before_cut(bytes: &[u8]) -> &[u8] {
    for back in 1..=bytes.len().min(3) {
        let at = bytes.len() - back;
        let needs = match bytes[at] {
            0x80..=0xBF => continue,
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        return if needs > back { &bytes[..at] } else { bytes };
    }
    bytes
}

#[cfg(windows)]
mod windows {
    use crate::exec::OutputOnceEnded;
    use codepage_strings::Coding;
    use std::process::{Command, Stdio};

    pub(super) fn read(bytes: &[u8]) -> Option<String> {
        let page = match console_page()? {
            UTF_8 => machine_page()?,
            page => page,
        };
        in_page(bytes, page)
    }

    const UTF_8: u16 = 65001;

    /// The console's code page. `chcp` shares this process's console as the program did, or gets
    /// a new one with the machine's default if this process has none, again as the program did.
    fn console_page() -> Option<u16> {
        last_number("chcp.com", &[])
    }

    /// The code page a console starts with. A shell that switches its console to UTF-8 still
    /// prints the rest of that line in the page it started with.
    fn machine_page() -> Option<u16> {
        let key = r"HKLM\SYSTEM\CurrentControlSet\Control\Nls\CodePage";
        last_number("reg.exe", &["query", key, "/v", "OEMCP"])
    }

    /// The number a system tool's answer ends with; the words before it follow the machine's language.
    fn last_number(tool: &str, args: &[&str]) -> Option<u16> {
        let system = std::env::var_os("SystemRoot")?;
        let said = Command::new(std::path::Path::new(&system).join("System32").join(tool))
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output_once_ended()
            .ok()?;
        let digits: Vec<u8> = said
            .stdout
            .into_iter()
            .rev()
            .skip_while(|b| !b.is_ascii_digit())
            .take_while(u8::is_ascii_digit)
            .collect();
        if digits.is_empty() {
            return None;
        }
        digits.iter().rev().try_fold(0u16, |page, digit| {
            page.checked_mul(10)?.checked_add(u16::from(digit - b'0'))
        })
    }

    /// Line by line, because one command can mix programs that print UTF-8 with ones that don't.
    fn in_page(bytes: &[u8], page: u16) -> Option<String> {
        // It didn't read them.
        if page == UTF_8 {
            return None;
        }
        let coding = Coding::new(page).ok()?;
        Some(
            bytes
                .split_inclusive(|b| *b == b'\n')
                .map(|line| match std::str::from_utf8(line) {
                    Ok(text) => text.into(),
                    Err(_) => coding.decode_lossy(line),
                })
                .collect(),
        )
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    mod tests {
        use super::in_page;

        #[test]
        fn each_line_is_read_in_the_character_set_it_was_printed_in() {
            assert_eq!(in_page(b"caf\x82 \x9c5\r\n", 437).unwrap(), "café £5\r\n");
            assert_eq!(in_page(b"caf\x82 \x9c5", 850).unwrap(), "café £5");
            assert_eq!(in_page(b"caf\xe9 \xa35", 1252).unwrap(), "café £5");
            assert_eq!(in_page(b"\x93\xfa\x96{", 932).unwrap(), "日本");
            let mixed = [b"caf\x82\n".as_slice(), "déjà\n".as_bytes()].concat();
            assert_eq!(in_page(&mixed, 437).unwrap(), "café\ndéjà\n");
            assert_eq!(in_page(b"caf\x82", 65001), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{after_cut, before_cut};

    #[test]
    fn a_letter_cut_by_a_limit_is_dropped_and_whole_ones_stay() {
        for letter in ["é", "→", "🐍"] {
            let text = format!("{letter} ok {letter}");
            let (bytes, size) = (text.as_bytes(), letter.len());
            assert_eq!(after_cut(bytes), bytes);
            assert_eq!(before_cut(bytes), bytes);
            for cut in 1..size {
                assert_eq!(after_cut(&bytes[cut..]), &bytes[size..]);
                let end = bytes.len() - size;
                assert_eq!(before_cut(&bytes[..end + cut]), &bytes[..end]);
            }
        }
        assert_eq!(after_cut(b""), b"");
        assert_eq!(before_cut(b"plain"), b"plain");
    }
}
