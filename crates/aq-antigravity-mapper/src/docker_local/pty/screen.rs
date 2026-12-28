//! Keep full-screen redraws and keyboard mode controls. Withhold OSC/DCS
//! strings (titles, clipboard, hyperlinks) and check visible bytes across
//! reads, ANSI formatting, line wraps, and login file replacement.
use super::login;
use anyhow::{Result, ensure};
use std::{path::Path, time::Duration};
use zeroize::{Zeroize, Zeroizing};

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Esc,
    Csi,
    String,
    StringEsc,
}

#[derive(Default)]
struct Filter {
    markers: Vec<Zeroizing<Vec<u8>>>,
    pending: Zeroizing<Vec<u8>>,
    visible: Zeroizing<Vec<u8>>,
    positions: Vec<usize>,
    escape: Escape,
}

impl Filter {
    fn remember(&mut self, value: &str) -> Result<()> {
        let marker = value.as_bytes();
        if !self.markers.iter().any(|v| v.as_slice() == marker) {
            ensure!(
                !marker.is_empty() && self.markers.len() < 64,
                "invalid Antigravity terminal marker set"
            );
            self.markers.push(Zeroizing::new(marker.to_vec()));
        }
        Ok(())
    }

    fn frame(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            use Escape::*;
            let mut visible = false;
            match self.escape {
                Text if byte == 27 => {
                    self.escape = Esc;
                    continue;
                }
                Esc if byte == b'[' => {
                    self.pending.push(27);
                    self.escape = Csi;
                }
                Esc if matches!(byte, b']' | b'P' | b'X' | b'^' | b'_') => {
                    self.escape = String;
                    continue;
                }
                Esc => {
                    self.escape = Text;
                    continue;
                }
                String | StringEsc => {
                    self.escape =
                        if byte == 7 || (matches!(self.escape, StringEsc) && byte == b'\\') {
                            Text
                        } else if byte == 27 {
                            StringEsc
                        } else {
                            String
                        };
                    continue;
                }
                Csi => {
                    ensure!(
                        (0x20..=0x7e).contains(&byte),
                        "invalid Antigravity terminal sequence"
                    );
                    if byte >= 0x40 {
                        self.escape = Text;
                    }
                }
                Text => visible = byte >= 0x20 && byte != 0x7f,
            }
            ensure!(
                self.pending.len() < 128 * 1024,
                "Antigravity terminal marker overflow"
            );
            if visible {
                self.positions.push(self.pending.len());
                self.visible.push(byte);
            }
            self.pending.push(byte);
            if visible {
                let mut start = 0;
                while start < self.visible.len() {
                    let suffix = &self.visible[start..];
                    if self.markers.iter().any(|s| s.as_slice() == suffix) {
                        for idx in &self.positions[start..] {
                            self.pending[*idx] = b'*';
                        }
                        start = self.visible.len();
                        break;
                    }
                    if self.markers.iter().any(|s| s.starts_with(suffix)) {
                        break;
                    }
                    start += 1;
                }
                if start > 0 {
                    self.positions.drain(..start);
                    self.visible[..start].zeroize();
                    self.visible.drain(..start);
                    if let Some(&cut) = self.positions.first() {
                        out.extend(self.pending.drain(..cut));
                        for pos in &mut self.positions {
                            *pos -= cut;
                        }
                    }
                }
            }
            if self.visible.is_empty() {
                out.append(&mut self.pending);
            }
        }
        Ok(out)
    }
}

pub(super) struct Screen<'a> {
    home: Option<&'a Path>,
    filter: Filter,
}
impl<'a> Screen<'a> {
    pub(super) fn new(
        home: &'a Path,
        login: Option<&login::Login>,
        capability: Option<&str>,
    ) -> Result<Self> {
        let mut filter = Filter::default();
        match (login, capability) {
            (Some(original), None) => {
                for marker in original.markers() {
                    filter.remember(marker)?;
                }
            }
            (None, Some(key)) => filter.remember(key)?,
            _ => anyhow::bail!("missing or ambiguous Antigravity terminal identity"),
        }
        Ok(Self {
            home: login.map(|_| home),
            filter,
        })
    }

    pub(super) async fn frame(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        if let Some(home) = self.home {
            // Do not forward a frame while the login is being rewritten.
            let mut tries = 0;
            let current = loop {
                match crate::home::read_login(home) {
                    Ok(v) => break v,
                    Err(_) if tries < 20 => {
                        tries += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(_) => anyhow::bail!("cannot verify current Antigravity terminal identity"),
                }
            };
            for marker in current.markers() {
                self.filter.remember(marker)?;
            }
        }
        self.filter.frame(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redraws_preserved_and_markers_filtered_at_every_split() {
        let raw = b"\x1b[?25lcli\x1b[0m\x1b]52;c;secret\x07token-9\r\n8\x1b[1m7 usr@local\x1b[?25h";
        for split in 0..=raw.len() {
            let mut f = Filter::default();
            f.remember("token-987").unwrap();
            f.remember("usr@local").unwrap();
            let mut out = f.frame(&raw[..split]).unwrap();
            out.extend(f.frame(&raw[split..]).unwrap());
            assert_eq!(
                out,
                b"\x1b[?25lcli\x1b[0m*******\r\n*\x1b[1m* *********\x1b[?25h"
            );
        }
    }
    #[test]
    fn overlapping_prefix_and_rotated_identity_remain_protected() {
        let mut f = Filter::default();
        f.remember("ababc").unwrap();
        assert!(f.frame(b"abab").unwrap().is_empty());
        f.remember("rotated").unwrap();
        assert_eq!(
            f.frame(b"abc rotated ababc!").unwrap(),
            b"ab***** ******* *****!"
        );
    }
}
