use std::fmt::Write;
use std::num::NonZeroU16;

pub const DEFAULT_ROWS: u16 = 24;
pub const DEFAULT_COLS: u16 = 80;
pub const MAX_ROWS: u16 = 500;
pub const MAX_COLS: u16 = 1000;

pub const RESET_INPUT_MODES: &str =
    "\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[0 q";

pub fn clamp_size(rows: u16, cols: u16) -> (u16, u16) {
    (rows.clamp(1, MAX_ROWS), cols.clamp(1, MAX_COLS))
}

#[derive(Default)]
pub struct QueryReplies {
    pending: Vec<u8>,
}

impl vt100::Callbacks for QueryReplies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first_param = params.first().and_then(|param| param.first()).copied();
        match (i1, c, first_param) {
            (None, 'c', None | Some(0)) => self.pending.extend_from_slice(b"\x1b[?1;2c"),
            (Some(b'>'), 'c', None | Some(0)) => self.pending.extend_from_slice(b"\x1b[>1;10;0c"),
            (None, 'n', Some(5)) => self.pending.extend_from_slice(b"\x1b[0n"),
            (None, 'n', Some(6)) => {
                let (row, col) = screen.cursor_position();
                self.pending
                    .extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            _ => {}
        }
    }
}

pub struct Terminal {
    parser: vt100::Parser<QueryReplies>,
}

impl Terminal {
    pub fn new(rows: u16, cols: u16) -> Self {
        let (rows, cols) = clamp_size(rows, cols);
        Self {
            parser: vt100::Parser::new_with_callbacks(
                non_zero(rows),
                non_zero(cols),
                0,
                QueryReplies::default(),
            ),
        }
    }

    pub fn process(&mut self, output: &[u8]) -> Vec<u8> {
        self.parser.process(output);
        std::mem::take(&mut self.parser.callbacks_mut().pending)
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = clamp_size(rows, cols);
        self.parser.set_size(non_zero(rows), non_zero(cols));
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }
}

pub fn full_frame(screen: &vt100::Screen) -> Vec<u8> {
    let (rows, cols) = size(screen);
    let mut frame = String::from("\x1b[m\x1b[H\x1b[2J");
    for row in 0..rows {
        if (0..cols).any(|col| !is_blank(screen, row, col)) {
            write_row(&mut frame, screen, row, cols);
        }
    }
    write_cursor(&mut frame, screen);
    frame.push_str(RESET_INPUT_MODES);
    frame.push_str(&screen.input_mode_formatted());
    frame.into_bytes()
}

pub fn diff_frame(screen: &vt100::Screen, shown: &vt100::Screen) -> Vec<u8> {
    let (rows, cols) = size(screen);
    let mut frame = String::new();
    for row in 0..rows {
        if (0..cols).any(|col| screen.cell(row, col) != shown.cell(row, col)) {
            write_row(&mut frame, screen, row, cols);
        }
    }
    let cursor_changed = screen.cursor_position() != shown.cursor_position()
        || screen.hide_cursor() != shown.hide_cursor();
    if !frame.is_empty() || cursor_changed {
        write_cursor(&mut frame, screen);
    }
    frame.push_str(&screen.input_mode_diff(shown));
    frame.into_bytes()
}

fn write_row(frame: &mut String, screen: &vt100::Screen, row: u16, cols: u16) {
    let _ = write!(frame, "\x1b[{};1H\x1b[m\x1b[2K", row + 1);
    let mut style = Style::default();
    let mut cursor_col = 0;
    let mut col = 0;
    while col < cols {
        let Some(cell) = screen.cell(row, col) else {
            break;
        };
        if cell.is_wide_continuation() || is_blank(screen, row, col) {
            col += 1;
            continue;
        }
        if cursor_col != col {
            let _ = write!(frame, "\x1b[{}G", col + 1);
        }
        let cell_style = Style::of(cell);
        if cell_style != style {
            cell_style.write(frame);
            style = cell_style;
        }
        if cell.has_contents() {
            frame.push_str(cell.contents());
            col += if cell.is_wide() { 2 } else { 1 };
            cursor_col = col;
        } else {
            frame.push_str("\x1b[X");
            col += 1;
        }
    }
}

fn write_cursor(frame: &mut String, screen: &vt100::Screen) {
    let (row, col) = screen.cursor_position();
    let visibility = if screen.hide_cursor() { 'l' } else { 'h' };
    let _ = write!(
        frame,
        "\x1b[m\x1b[{};{}H\x1b[?25{visibility}",
        row + 1,
        col + 1
    );
}

fn is_blank(screen: &vt100::Screen, row: u16, col: u16) -> bool {
    screen
        .cell(row, col)
        .is_none_or(|cell| !cell.has_contents() && Style::of(cell) == Style::default())
}

fn size(screen: &vt100::Screen) -> (u16, u16) {
    let (rows, cols) = screen.size();
    (rows.get(), cols.get())
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
struct Style {
    foreground: vt100::Color,
    background: vt100::Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

impl Style {
    fn of(cell: &vt100::Cell) -> Self {
        Self {
            foreground: cell.fgcolor(),
            background: cell.bgcolor(),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        }
    }

    fn write(&self, frame: &mut String) {
        frame.push_str("\x1b[0");
        let flags = [
            (self.bold, 1),
            (self.dim, 2),
            (self.italic, 3),
            (self.underline, 4),
            (self.inverse, 7),
        ];
        for (_, code) in flags.iter().filter(|(enabled, _)| *enabled) {
            let _ = write!(frame, ";{code}");
        }
        write_color(frame, self.foreground, 38);
        write_color(frame, self.background, 48);
        frame.push('m');
    }
}

fn write_color(frame: &mut String, color: vt100::Color, selector: u8) {
    let _ = match color {
        vt100::Color::Default => Ok(()),
        vt100::Color::Idx(index) => write!(frame, ";{selector};5;{index}"),
        vt100::Color::Rgb(red, green, blue) => {
            write!(frame, ";{selector};2;{red};{green};{blue}")
        }
    };
}

fn non_zero(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value).unwrap_or(NonZeroU16::MIN)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn assert_same_screen(client: &vt100::Screen, server: &vt100::Screen) {
        let (rows, cols) = size(server);
        assert_eq!(size(client), (rows, cols));
        for row in 0..rows {
            for col in 0..cols {
                assert_eq!(
                    client.cell(row, col),
                    server.cell(row, col),
                    "cell at row {row}, column {col}"
                );
            }
        }
        let (server_row, server_col) = server.cursor_position();
        assert_eq!(
            client.cursor_position(),
            (server_row, server_col.min(cols - 1))
        );
        assert_eq!(client.hide_cursor(), server.hide_cursor());
        assert_eq!(client.application_keypad(), server.application_keypad());
        assert_eq!(client.application_cursor(), server.application_cursor());
        assert_eq!(client.bracketed_paste(), server.bracketed_paste());
        assert_eq!(client.mouse_protocol_mode(), server.mouse_protocol_mode());
        assert_eq!(
            client.mouse_protocol_encoding(),
            server.mouse_protocol_encoding()
        );
        assert_eq!(client.cursor_style(), server.cursor_style());
    }

    #[test]
    fn answers_device_attributes_and_cursor_position() {
        let mut terminal = Terminal::new(24, 80);
        assert_eq!(terminal.process(b"\x1b[c"), b"\x1b[?1;2c");
        assert_eq!(terminal.process(b"\x1b[>c"), b"\x1b[>1;10;0c");
        assert_eq!(terminal.process(b"\x1b[5n"), b"\x1b[0n");
        assert_eq!(terminal.process(b"\x1b[3;5H\x1b[6n"), b"\x1b[3;5R");
        assert_eq!(terminal.process(b"plain text"), b"");
    }

    #[test]
    fn size_is_clamped() {
        let mut terminal = Terminal::new(0, 0);
        terminal.resize(0, 10);
        assert_eq!(size(terminal.screen()), (1, 10));
        terminal.resize(u16::MAX, u16::MAX);
        assert_eq!(size(terminal.screen()), (MAX_ROWS, MAX_COLS));
    }

    #[test]
    fn full_frame_reproduces_styles_and_wide_characters() {
        let mut server = Terminal::new(5, 20);
        server.process(
            "plain \x1b[1;3;4;38;5;200;48;2;1;2;3mstyled\x1b[m \x1b[7m漢字\x1b[m\r\n\x1b[2mdim\x1b[m\x1b[4;10Hend\x1b[?25l"
                .as_bytes(),
        );
        let mut client = Terminal::new(5, 20);
        client.process(&full_frame(server.screen()));
        assert_same_screen(client.screen(), server.screen());
    }

    #[test]
    fn full_frame_clears_modes_left_on_a_used_terminal() {
        let mut client = Terminal::new(5, 20);
        client.process(b"stale text\x1b[?1002h\x1b[?1006h\x1b[5 q\x1b[?25l\x1b[?1h\x1b[?2004h");
        let server = Terminal::new(5, 20);
        client.process(&full_frame(server.screen()));
        assert_same_screen(client.screen(), server.screen());
    }

    #[test]
    fn identical_screens_have_an_empty_diff() {
        let mut server = Terminal::new(5, 20);
        server.process(b"same \x1b[31mcontent\x1b[m");
        assert!(diff_frame(server.screen(), &server.screen().clone()).is_empty());
    }
}
