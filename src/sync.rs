use crate::terminal;

pub const WINDOW: u64 = 2;

#[derive(Default)]
pub struct FrameSync {
    sent: Option<vt100::Screen>,
    last_sent: u64,
    acked: u64,
}

impl FrameSync {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.sent = None;
        self.acked = self.last_sent;
    }

    pub fn ack(&mut self, seq: u64) {
        if seq > self.acked && seq <= self.last_sent {
            self.acked = seq;
        }
    }

    pub fn can_send(&self) -> bool {
        self.last_sent - self.acked < WINDOW
    }

    pub fn next_frame(&mut self, screen: &vt100::Screen) -> Option<(u64, Vec<u8>)> {
        if !self.can_send() {
            return None;
        }
        let data = match &self.sent {
            Some(sent) => terminal::diff_frame(screen, sent),
            None => terminal::full_frame(screen),
        };
        if data.is_empty() {
            return None;
        }
        self.sent = Some(screen.clone());
        self.last_sent += 1;
        Some((self.last_sent, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Terminal;
    use crate::terminal::tests::assert_same_screen;

    fn apply(client: &mut Terminal, frame: Option<(u64, Vec<u8>)>) -> u64 {
        let (seq, data) = frame.expect("expected a frame");
        client.process(&data);
        seq
    }

    #[test]
    fn first_frame_is_full_state_and_later_frames_are_diffs() {
        let mut server = Terminal::new(24, 80);
        let mut client = Terminal::new(24, 80);
        let mut sync = FrameSync::new();

        server.process(b"hello \x1b[31mred\x1b[m world");
        let seq = apply(&mut client, sync.next_frame(server.screen()));
        sync.ack(seq);
        assert_eq!(client.screen().contents(), server.screen().contents());

        server.process(b"\r\nsecond line");
        let (seq, diff) = sync.next_frame(server.screen()).unwrap();
        assert!(diff.len() < terminal::full_frame(server.screen()).len());
        client.process(&diff);
        sync.ack(seq);
        assert_same_screen(client.screen(), server.screen());
    }

    #[test]
    fn unchanged_screen_sends_nothing() {
        let mut server = Terminal::new(24, 80);
        let mut sync = FrameSync::new();
        server.process(b"static");
        let (seq, _) = sync.next_frame(server.screen()).unwrap();
        sync.ack(seq);
        assert!(sync.next_frame(server.screen()).is_none());
    }

    #[test]
    fn slow_client_skips_intermediate_states() {
        let mut server = Terminal::new(24, 80);
        let mut client = Terminal::new(24, 80);
        let mut sync = FrameSync::new();
        let mut delivered = Vec::new();

        for round in 0..1000u32 {
            server.process(format!("\x1b[H\x1b[2Jframe {round}").as_bytes());
            if let Some(frame) = sync.next_frame(server.screen()) {
                delivered.push(frame);
            }
        }
        assert_eq!(delivered.len() as u64, WINDOW);
        assert!(!sync.can_send());

        for frame in delivered.drain(..) {
            let seq = apply(&mut client, Some(frame));
            sync.ack(seq);
        }
        apply(&mut client, sync.next_frame(server.screen()));
        assert_eq!(client.screen().contents(), "frame 999");
    }

    #[test]
    fn reset_sends_full_state_again_and_ignores_stale_acks() {
        let mut server = Terminal::new(24, 80);
        let mut sync = FrameSync::new();
        server.process(b"before reconnect");
        let (first, _) = sync.next_frame(server.screen()).unwrap();
        server.process(b" more");
        sync.next_frame(server.screen()).unwrap();
        assert!(!sync.can_send());

        sync.reset();
        sync.ack(first);
        assert!(sync.can_send());

        let mut fresh_client = Terminal::new(24, 80);
        apply(&mut fresh_client, sync.next_frame(server.screen()));
        assert_eq!(fresh_client.screen().contents(), "before reconnect more");
    }

    #[test]
    fn deleting_a_line_below_wrapped_text_keeps_the_wrapped_rows() {
        let mut server = Terminal::new(4, 10);
        let mut client = Terminal::new(4, 10);
        let mut sync = FrameSync::new();
        let steps: [&[u8]; 3] = [&[b'x'; 25], b"\x1b[r\t", b"abc\x1b[M"];
        for step in steps {
            server.process(step);
            let seq = apply(&mut client, sync.next_frame(server.screen()));
            sync.ack(seq);
        }
        assert_same_screen(client.screen(), server.screen());
    }

    #[test]
    fn random_output_resets_and_skipped_frames_keep_the_client_in_sync() {
        const PIECES: [&str; 40] = [
            "a",
            "hello world",
            "xxxxxxxxxxxxxxxxxxxxxxxxx",
            "\r\n",
            "\r",
            "\t",
            "\x08",
            "漢字",
            "é",
            "\x1b[H",
            "\x1b[2J",
            "\x1b[K",
            "\x1b[1K",
            "\x1b[J",
            "\x1b[M",
            "\x1b[L",
            "\x1b[P",
            "\x1b[@",
            "\x1b[3;4H",
            "\x1b[A",
            "\x1b[B",
            "\x1b[5C",
            "\x1b[2D",
            "\x1b[r",
            "\x1b[2;3r",
            "\x1bM",
            "\x1b[S",
            "\x1b[T",
            "\x1b[1;31m",
            "\x1b[48;5;22m",
            "\x1b[38;2;9;8;7m",
            "\x1b[7m",
            "\x1b[m",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b[?25l",
            "\x1b[?25h",
            "\x1b[?1002h\x1b[?1006h",
            "\x1b[?1002l\x1b[?1006l",
            "\x1b[5 q",
        ];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |limit: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % limit
        };

        for _ in 0..300 {
            let mut server = Terminal::new(4, 10);
            let mut client = Terminal::new(4, 10);
            let mut sync = FrameSync::new();
            for _ in 0..200 {
                for _ in 0..=random(3) {
                    server.process(PIECES[random(PIECES.len())].as_bytes());
                }
                if random(10) == 0 {
                    sync.reset();
                }
                if random(4) == 0 {
                    continue;
                }
                if let Some((seq, data)) = sync.next_frame(server.screen()) {
                    client.process(&data);
                    sync.ack(seq);
                }
                assert_same_screen(client.screen(), server.screen());
            }
        }
    }
}
