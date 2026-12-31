// Output format matches yajl 2 (used by fmp2json in FMP Tools) with
// yajl_gen_beautify on.
//! A minimal JSON generator that writes the same bytes as yajl's beautify mode.

#[derive(Clone, Copy, PartialEq)]
enum State {
    Start,
    MapStart,
    MapKey,
    MapVal,
    ArrayStart,
    InArray,
    Complete,
}

pub struct Gen<'a> {
    out: &'a mut Vec<u8>,
    state: Vec<State>,
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

impl<'a> Gen<'a> {
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        Gen { out, state: vec![State::Start] }
    }

    #[inline]
    fn top(&self) -> State {
        *self.state.last().unwrap()
    }

    #[inline]
    fn sep(&mut self) {
        match self.top() {
            State::MapKey | State::InArray => self.out.extend_from_slice(b",\n"),
            State::MapVal => self.out.extend_from_slice(b": "),
            _ => {}
        }
    }

    #[inline]
    fn indent(&mut self) {
        if self.top() != State::MapVal {
            for _ in 0..self.state.len() - 1 {
                self.out.extend_from_slice(b"    ");
            }
        }
    }

    #[inline]
    fn appended_atom(&mut self) {
        let s = self.state.last_mut().unwrap();
        *s = match *s {
            State::Start => State::Complete,
            State::MapStart | State::MapKey => State::MapVal,
            State::ArrayStart => State::InArray,
            State::MapVal => State::MapKey,
            other => other,
        };
    }

    #[inline]
    fn final_newline(&mut self) {
        if self.top() == State::Complete {
            self.out.push(b'\n');
        }
    }

    pub fn string(&mut self, s: &[u8]) {
        self.sep();
        self.indent();
        self.out.push(b'"');
        let mut beg = 0;
        for (i, &b) in s.iter().enumerate() {
            let esc: &[u8] = match b {
                b'\r' => b"\\r",
                b'\n' => b"\\n",
                b'\\' => b"\\\\",
                b'"' => b"\\\"",
                0x0C => b"\\f",
                0x08 => b"\\b",
                b'\t' => b"\\t",
                b if b < 32 => {
                    self.out.extend_from_slice(&s[beg..i]);
                    self.out.extend_from_slice(b"\\u00");
                    self.out.push(HEX[(b >> 4) as usize]);
                    self.out.push(HEX[(b & 15) as usize]);
                    beg = i + 1;
                    continue;
                }
                _ => continue,
            };
            self.out.extend_from_slice(&s[beg..i]);
            self.out.extend_from_slice(esc);
            beg = i + 1;
        }
        self.out.extend_from_slice(&s[beg..]);
        self.out.push(b'"');
        self.appended_atom();
        self.final_newline();
    }

    fn open(&mut self, c: u8, st: State) {
        self.sep();
        self.indent();
        self.state.push(st);
        self.out.push(c);
        self.out.push(b'\n');
        self.final_newline();
    }

    fn close(&mut self, c: u8) {
        self.state.pop();
        self.out.push(b'\n');
        self.appended_atom();
        self.indent();
        self.out.push(c);
        self.final_newline();
    }

    /// Write out what is buffered once it passes `limit` bytes.
    pub fn drain_to<W: std::io::Write>(&mut self, w: &mut W, limit: usize) -> std::io::Result<()> {
        if self.out.len() >= limit {
            w.write_all(self.out)?;
            self.out.clear();
        }
        Ok(())
    }

    pub fn map_open(&mut self) {
        self.open(b'{', State::MapStart)
    }
    pub fn map_close(&mut self) {
        self.close(b'}')
    }
    pub fn array_open(&mut self) {
        self.open(b'[', State::ArrayStart)
    }
    pub fn array_close(&mut self) {
        self.close(b']')
    }
}
