pub(crate) const SEED: u64 = 0x2026_1227_f07f_0005;

pub(crate) fn cases(count: usize) -> impl Iterator<Item = (usize, u64)> {
    let mut state = SEED;
    (0..count).map(move |i| {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = state;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (i, x ^ (x >> 31))
    })
}

// Minimal SFNT with a UTF-16 family record. It exercises parsing, not OS rendering.
pub(crate) fn font(family: &str) -> Vec<u8> {
    let mut bytes = vec![0; 76];
    bytes[..6].copy_from_slice(&[0, 1, 0, 0, 0, 4]);
    let mut head = vec![0; 54];
    head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
    let name: Vec<_> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut names = vec![0, 0, 0, 1, 0, 18, 0, 3, 0, 1, 4, 9, 0, 1];
    names.extend_from_slice(&(name.len() as u16).to_be_bytes());
    names.extend_from_slice(&[0, 0]);
    names.extend(name);
    for (i, (tag, data)) in [
        (b"head", head),
        (b"hhea", vec![0; 36]),
        (b"maxp", vec![0, 1, 0, 0, 0, 1]),
        (b"name", names),
    ]
    .into_iter()
    .enumerate()
    {
        let start = 12 + i * 16;
        let offset = bytes.len() as u32;
        bytes[start..start + 4].copy_from_slice(tag);
        bytes[start + 8..start + 12].copy_from_slice(&offset.to_be_bytes());
        bytes[start + 12..start + 16].copy_from_slice(&(data.len() as u32).to_be_bytes());
        bytes.extend(data);
    }
    bytes
}

#[cfg(windows)]
pub(crate) struct Junction(std::path::PathBuf);

#[cfg(windows)]
impl Junction {
    // Both the link and its sibling target live in the same disposable fixture.
    pub(crate) fn new(root: &std::path::Path, name: &str) -> std::io::Result<Self> {
        use std::{fs, io, process::Output};

        let link = root.join(name);
        let target = root.join("peer");
        // cmd /u writes redirected built-in command output as UTF-16LE, independent
        // of the machine's console code page.
        let decode = |bytes: &[u8]| {
            let units: Vec<_> = bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        };
        let failure = |stage: &str, reason: &str, output: Option<&Output>| {
            io::Error::other(format!(
                "junction stage={stage}: {reason}; cwd={} link={} target={} status={} stdout={:?} stderr={:?}",
                root.display(),
                link.display(),
                target.display(),
                output.map_or_else(|| "not run".into(), |o| o.status.to_string()),
                output.map(|o| decode(&o.stdout)),
                output.map(|o| decode(&o.stderr)),
            ))
        };
        if !root.is_absolute()
            || name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(failure(
                "paths",
                "expected absolute fixture root and simple name",
                None,
            ));
        }
        fs::create_dir_all(&target).map_err(|e| failure("create peer", &e.to_string(), None))?;
        let command = std::path::PathBuf::from(
            std::env::var_os("SystemRoot")
                .ok_or_else(|| failure("locate cmd", "no SystemRoot", None))?,
        )
        .join("System32")
        .join("cmd.exe");
        let result = std::process::Command::new(command)
            .current_dir(root)
            .args(["/d", "/u", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .map_err(|e| failure("spawn mklink", &e.to_string(), None))?;
        if !result.status.success() {
            return Err(failure("mklink /J", "command failed", Some(&result)));
        }
        let verify = |stage, e: io::Error| failure(stage, &e.to_string(), Some(&result));
        let metadata = fs::symlink_metadata(&link).map_err(|e| verify("inspect link", e))?;
        if !fontferry_core::filesystem::is_link(&metadata) {
            return Err(failure(
                "inspect link",
                "not a reparse point",
                Some(&result),
            ));
        }
        let junction = Self(link.clone());
        if fs::canonicalize(&link).map_err(|e| verify("resolve link", e))?
            != fs::canonicalize(&target).map_err(|e| verify("resolve peer", e))?
        {
            return Err(failure(
                "verify target",
                "junction does not resolve to peer",
                Some(&result),
            ));
        }
        Ok(junction)
    }
}

#[cfg(windows)]
impl Drop for Junction {
    fn drop(&mut self) {
        // Never recurse through the junction.
        let _ = std::fs::remove_dir(&self.0);
    }
}
