//! Which refs a `git-receive-pack` response says the host updated, read as
//! the response streams to git.

use std::collections::HashSet;

/// The most report-status kept; refs reported past it count as not updated.
const REPORT_LIMIT: usize = 1024 * 1024;

/// The longest pkt-line its four hex digits can name; more left unread is no
/// pkt-line.
const MAX_PKT_LINE: usize = 0xffff;

/// Reads one response's report-status, chunk by chunk.
pub(super) struct PushReport {
    side_band: bool,
    /// Response bytes ending in an incomplete pkt-line, at most one such line.
    raw: Vec<u8>,
    /// The report-status pkt-lines, out of their side band.
    status: Vec<u8>,
    ended: bool,
}

impl PushReport {
    /// `side_band` is whether the push asked for one, which wraps the report.
    pub(super) fn new(side_band: bool) -> Self {
        Self {
            side_band,
            raw: Vec::new(),
            status: Vec::new(),
            ended: false,
        }
    }

    /// Takes the next chunk; answers the full name of each updated ref once,
    /// when `chunk` ends the report.
    pub(super) fn feed(&mut self, chunk: &[u8]) -> Option<HashSet<String>> {
        if self.ended {
            return None;
        }
        if self.side_band {
            self.raw.extend_from_slice(chunk);
            let mut lines = PktLines(&self.raw);
            for line in lines.by_ref() {
                // Bands 2 and 3 carry progress and a fatal error.
                if let Some([1, payload @ ..]) = line {
                    self.status.extend_from_slice(payload);
                }
            }
            let rest = lines.0.len();
            self.raw.drain(..self.raw.len() - rest);
            if rest > MAX_PKT_LINE {
                self.ended = true;
                return None;
            }
        } else {
            self.status.extend_from_slice(chunk);
        }
        self.status.truncate(REPORT_LIMIT);
        self.ended =
            PktLines(&self.status).any(|line| line.is_none()) || self.status.len() == REPORT_LIMIT;
        self.ended.then(|| updated(&self.status))
    }
}

/// Each ref `status` reports `ok` and never `ng`; none when the host could
/// not unpack the push.
fn updated(status: &[u8]) -> HashSet<String> {
    let mut ok = HashSet::new();
    let mut refused = HashSet::new();
    for line in PktLines(status).map_while(|line| line) {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\n');
        if let Some(unpack) = line.strip_prefix("unpack ") {
            if unpack != "ok" {
                return HashSet::new();
            }
        } else if let Some(name) = line.strip_prefix("ok ") {
            ok.insert(name.to_string());
        } else if let Some(rest) = line.strip_prefix("ng ") {
            let name = rest.split(' ').next().unwrap_or(rest);
            refused.insert(name.to_string());
        }
    }
    ok.retain(|name| !refused.contains(name));
    ok
}

/// The pkt-lines at the start of a buffer: a payload each, `None` for a flush.
/// Stops at an incomplete or unreadable one, leaving it in the buffer.
pub(super) struct PktLines<'a>(pub(super) &'a [u8]);

impl<'a> Iterator for PktLines<'a> {
    type Item = Option<&'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        let header = std::str::from_utf8(self.0.get(..4)?).ok()?;
        let length = usize::from_str_radix(header, 16).ok()?;
        if length < 4 {
            self.0 = &self.0[4..];
            return Some(None);
        }
        let payload = self.0.get(4..length)?;
        self.0 = &self.0[length..];
        Some(Some(payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(payload: &[u8]) -> Vec<u8> {
        let mut out = format!("{:04x}", payload.len() + 4).into_bytes();
        out.extend_from_slice(payload);
        out
    }

    fn status(lines: &[&str]) -> Vec<u8> {
        let mut out: Vec<u8> = lines.iter().flat_map(|l| pkt(l.as_bytes())).collect();
        out.extend_from_slice(b"0000");
        out
    }

    /// `status` in band 1, `size` bytes a packet, between two progress lines.
    fn banded(status: &[u8], size: usize) -> Vec<u8> {
        let mut out = pkt(b"\x02remote: ok refs/heads/progress\n");
        for chunk in status.chunks(size) {
            out.extend(pkt(&[b"\x01", chunk].concat()));
        }
        out.extend(pkt(b"\x02remote: done\n"));
        out.extend_from_slice(b"0000");
        out
    }

    const MIXED: &[&str] = &[
        "unpack ok\n",
        "ok refs/heads/a\n",
        "option old-oid 1111\n",
        "ng refs/heads/b protected branch hook declined\n",
        "ok refs/heads/c\n",
        "ng refs/heads/c failed\n",
    ];

    #[test]
    fn only_a_ref_reported_ok_is_updated_however_the_response_is_split() {
        let status = status(MIXED);
        for (side_band, response) in [
            (false, status.clone()),
            (true, banded(&status, 7)),
            (true, banded(&status, 995)),
        ] {
            for size in [1, 5, response.len()] {
                let mut report = PushReport::new(side_band);
                let answers: Vec<_> = response
                    .chunks(size)
                    .filter_map(|chunk| report.feed(chunk))
                    .collect();
                assert_eq!(
                    answers,
                    [HashSet::from(["refs/heads/a".to_string()])],
                    "side_band={side_band} size={size}"
                );
            }
        }
    }

    #[test]
    fn a_failed_unpack_or_a_report_that_breaks_off_updates_nothing() {
        let failed = status(&["unpack index-pack abnormal exit\n", "ok refs/heads/a\n"]);
        assert_eq!(PushReport::new(false).feed(&failed), Some(HashSet::new()));

        let whole = status(&["unpack ok\n", "ok refs/heads/a\n"]);
        assert_eq!(PushReport::new(false).feed(&whole[..whole.len() - 4]), None);
        assert_eq!(PushReport::new(true).feed(b"not a pkt-line"), None);
    }
}
