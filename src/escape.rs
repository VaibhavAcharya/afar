pub const ESCAPE_KEY: u8 = 0x1e;

#[derive(Default)]
pub struct EscapeFilter {
    armed: bool,
}

pub struct Filtered {
    pub input: Vec<u8>,
    pub quit: bool,
}

impl EscapeFilter {
    pub fn feed(&mut self, bytes: &[u8]) -> Filtered {
        let mut input = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            if !self.armed {
                if byte == ESCAPE_KEY {
                    self.armed = true;
                } else {
                    input.push(byte);
                }
                continue;
            }
            self.armed = false;
            match byte {
                b'.' => return Filtered { input, quit: true },
                ESCAPE_KEY | b'^' => input.push(ESCAPE_KEY),
                _ => {
                    input.push(ESCAPE_KEY);
                    input.push(byte);
                }
            }
        }
        Filtered { input, quit: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_normal_input_through() {
        let mut filter = EscapeFilter::default();
        let filtered = filter.feed(b"ls -la\r");
        assert_eq!(filtered.input, b"ls -la\r");
        assert!(!filtered.quit);
    }

    #[test]
    fn escape_then_dot_quits_across_reads() {
        let mut filter = EscapeFilter::default();
        let first = filter.feed(&[b'a', ESCAPE_KEY]);
        assert_eq!(first.input, b"a");
        assert!(!first.quit);
        let second = filter.feed(b".ignored");
        assert!(second.input.is_empty());
        assert!(second.quit);
    }

    #[test]
    fn escape_twice_sends_one_literal_escape_key() {
        let mut filter = EscapeFilter::default();
        assert_eq!(filter.feed(&[ESCAPE_KEY, ESCAPE_KEY]).input, [ESCAPE_KEY]);
        assert_eq!(filter.feed(&[ESCAPE_KEY, b'^']).input, [ESCAPE_KEY]);
    }

    #[test]
    fn escape_then_other_key_sends_both() {
        let mut filter = EscapeFilter::default();
        assert_eq!(filter.feed(&[ESCAPE_KEY, b'x']).input, [ESCAPE_KEY, b'x']);
    }
}
