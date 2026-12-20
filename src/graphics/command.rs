//! Kitty graphics control-data parser and reply formatting.
//!
//! Kitty uses the same key for different fields depending on the action, so
//! the wire names are preserved until dispatch (notably r, c, X, Y, s, v, z).

use super::Error;
use super::pixels;

#[derive(Clone)]
pub(super) struct Command {
    pub(super) a: u8,
    pub(super) e: u8,
    pub(super) t: u8,
    pub(super) o: u8,
    pub(super) d: u8,
    pub(super) q: u32,
    pub(super) m: u32,
    pub(super) f: u32,
    pub(super) s: u32,
    pub(super) v: u32,
    pub(super) s_cap: u32,
    pub(super) o_cap: u32,
    pub(super) i: u32,
    pub(super) i_cap: u32,
    pub(super) p: u32,
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) w: u32,
    pub(super) h: u32,
    pub(super) x_offset: u32,
    pub(super) y_offset: u32,
    pub(super) c: u32,
    pub(super) r: u32,
    pub(super) c_flag: u32,
    pub(super) u_flag: u32,
    pub(super) z: i32,
    pub(super) parent: u32,
    pub(super) parent_id: u32,
    pub(super) h_offset: i32,
    pub(super) v_offset: i32,
    pub(super) n_flag: u32,
}

impl Default for Command {
    fn default() -> Self {
        Self {
            a: b't',
            e: 0,
            t: b'd',
            o: 0,
            d: b'a',
            q: 0,
            m: 0,
            f: 32,
            s: 0,
            v: 0,
            s_cap: 0,
            o_cap: 0,
            i: 0,
            i_cap: 0,
            p: 0,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            x_offset: 0,
            y_offset: 0,
            c: 0,
            r: 0,
            c_flag: 0,
            u_flag: 0,
            z: 0,
            parent: 0,
            parent_id: 0,
            h_offset: 0,
            v_offset: 0,
            n_flag: 0,
        }
    }
}

fn parse_u32(value: &[u8], invalid: &mut bool) -> u32 {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        *invalid = true;
        return 0;
    }
    match std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.parse::<u32>().ok())
    {
        Some(number) => number,
        None => {
            *invalid = true;
            0
        }
    }
}

fn parse_i32(value: &[u8], invalid: &mut bool) -> i32 {
    let digits = value.strip_prefix(b"-").unwrap_or(value);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        *invalid = true;
        return 0;
    }
    match std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.parse::<i32>().ok())
    {
        Some(number) => number,
        None => {
            *invalid = true;
            0
        }
    }
}

impl Command {
    pub(super) fn parse(&mut self, control: &[u8]) -> Result<(), Error> {
        let mut invalid = false;
        for pair in control.split(|&byte| byte == b',') {
            if pair.is_empty() {
                continue;
            }
            if pair.len() < 3 || pair[1] != b'=' {
                invalid = true;
                continue;
            }
            let value = &pair[2..];
            match pair[0] {
                b'a' => {
                    if value.len() != 1 || !value[0].is_ascii_alphabetic() {
                        invalid = true;
                    } else {
                        self.a = value[0];
                    }
                }
                b'e' => {
                    if value.len() != 1 || !value[0].is_ascii_alphabetic() {
                        invalid = true;
                    } else {
                        self.e = value[0];
                    }
                }
                b't' => {
                    if value.len() != 1 || !value[0].is_ascii_alphabetic() {
                        invalid = true;
                    } else {
                        self.t = value[0];
                    }
                }
                b'o' => {
                    if value.len() != 1 || !value[0].is_ascii_alphabetic() {
                        invalid = true;
                    } else {
                        self.o = value[0];
                    }
                }
                b'd' => {
                    if value.len() != 1 || !value[0].is_ascii_alphabetic() {
                        invalid = true;
                    } else {
                        self.d = value[0];
                    }
                }
                b'q' => self.q = parse_u32(value, &mut invalid),
                b'm' => self.m = parse_u32(value, &mut invalid),
                b'f' => self.f = parse_u32(value, &mut invalid),
                b's' => self.s = parse_u32(value, &mut invalid),
                b'v' => self.v = parse_u32(value, &mut invalid),
                b'S' => self.s_cap = parse_u32(value, &mut invalid),
                b'O' => self.o_cap = parse_u32(value, &mut invalid),
                b'i' => self.i = parse_u32(value, &mut invalid),
                b'I' => self.i_cap = parse_u32(value, &mut invalid),
                b'p' => self.p = parse_u32(value, &mut invalid),
                b'x' => self.x = parse_u32(value, &mut invalid),
                b'y' => self.y = parse_u32(value, &mut invalid),
                b'w' => self.w = parse_u32(value, &mut invalid),
                b'h' => self.h = parse_u32(value, &mut invalid),
                b'X' => self.x_offset = parse_u32(value, &mut invalid),
                b'Y' => self.y_offset = parse_u32(value, &mut invalid),
                b'c' => self.c = parse_u32(value, &mut invalid),
                b'r' => self.r = parse_u32(value, &mut invalid),
                b'C' => self.c_flag = parse_u32(value, &mut invalid),
                b'U' => self.u_flag = parse_u32(value, &mut invalid),
                b'z' => self.z = parse_i32(value, &mut invalid),
                b'P' => self.parent = parse_u32(value, &mut invalid),
                b'Q' => self.parent_id = parse_u32(value, &mut invalid),
                b'H' => self.h_offset = parse_i32(value, &mut invalid),
                b'V' => self.v_offset = parse_i32(value, &mut invalid),
                b'N' => self.n_flag = parse_u32(value, &mut invalid),
                _ => {}
            }
        }
        if invalid
            || self.q > 2
            || self.m > 1
            || (self.i != 0 && self.i_cap != 0)
            || (self.e != 0 && self.a != b'q')
            || (self.a == b'q' && self.i == 0)
        {
            return Err(Error::Malformed);
        }
        Ok(())
    }

    pub(super) fn source(&self) -> pixels::Source {
        pixels::Source {
            format: self.f,
            width: self.s,
            height: self.v,
            medium: self.t,
            compressed: self.o == b'z',
            size: self.s_cap,
            offset: self.o_cap,
        }
    }

    pub(super) fn is_continuation(control: &[u8], frame: bool) -> bool {
        for part in control.split(|&byte| byte == b',') {
            if part.is_empty() {
                continue;
            }
            if part[0] != b'm' && part[0] != b'q' && !(frame && part == b"a=f") {
                return false;
            }
        }
        true
    }

    fn supported(&self, key: u8) -> bool {
        let keys: &[u8] = match self.e {
            b't' | b'q' => b"ftosvSON",
            b'T' => b"ftosvSONpxywhXYcrCUzPQHV",
            b'p' => b"pxywhXYcrCUzPQHV",
            b'd' => b"dpxyzr",
            b'f' => b"ftosvSONxycrzXY",
            b'a' => b"srvzc",
            b'c' => b"crxywhXYC",
            _ => return false,
        };
        if !keys.contains(&key) {
            return false;
        }
        match key {
            b'f' => {
                self.f == 24 || self.f == 100 || ((self.f == 8 || self.f == 16) && self.e != b'f')
            }
            b't' => self.t == b'f' || self.t == b's' || self.t == b't',
            b'o' => self.o == b'z',
            b'U' => self.u_flag == 1,
            b'C' => self.c_flag == 1,
            b's' => self.e != b'a' || self.s <= 3,
            b'X' => self.e != b'f' || self.x_offset == 1,
            b'd' => b"aAcCfFiInNpPqQrRxXyYzZ".contains(&self.d),
            b'N' => self.n_flag == 1,
            _ => true,
        }
    }

    pub(super) fn reply(&self, output: &mut Vec<u8>, failure: Option<Error>) {
        if (self.i == 0 && self.i_cap == 0) || self.q >= 2 || (self.q == 1 && failure.is_none()) {
            return;
        }
        use std::io::Write as _;
        let message = match failure {
            Some(error) => error.message(self),
            None => "OK",
        };
        let _ = write!(output, "\x1b_Gi={}", self.i);
        if self.i_cap != 0 {
            let _ = write!(output, ",I={}", self.i_cap);
        }
        if self.e != 0 && failure.is_none() {
            if b"tTpqdafc".contains(&self.e) {
                let _ = write!(output, ",e={}", self.e as char);
                let defaults = Command::default();
                macro_rules! echo {
                    ($name:expr, $field:ident) => {
                        if self.$field != defaults.$field && self.supported($name) {
                            self.$field.echo(output, $name);
                        }
                    };
                }
                echo!(b'a', a);
                echo!(b'e', e);
                echo!(b't', t);
                echo!(b'o', o);
                echo!(b'd', d);
                echo!(b'q', q);
                echo!(b'm', m);
                echo!(b'f', f);
                echo!(b's', s);
                echo!(b'v', v);
                echo!(b'S', s_cap);
                echo!(b'O', o_cap);
                echo!(b'i', i);
                echo!(b'I', i_cap);
                echo!(b'p', p);
                echo!(b'x', x);
                echo!(b'y', y);
                echo!(b'w', w);
                echo!(b'h', h);
                echo!(b'X', x_offset);
                echo!(b'Y', y_offset);
                echo!(b'c', c);
                echo!(b'r', r);
                echo!(b'C', c_flag);
                echo!(b'U', u_flag);
                echo!(b'z', z);
                echo!(b'P', parent);
                echo!(b'Q', parent_id);
                echo!(b'H', h_offset);
                echo!(b'V', v_offset);
                echo!(b'N', n_flag);
            }
        } else if self.p != 0 {
            let _ = write!(output, ",p={}", self.p);
        }
        if self.a == b'f' && self.r != 0 {
            let _ = write!(output, ",r={}", self.r);
        }
        let _ = write!(output, ";{message}\x1b\\");
    }
}

trait EchoValue {
    fn echo(self, output: &mut Vec<u8>, name: u8);
}

impl EchoValue for u8 {
    fn echo(self, output: &mut Vec<u8>, name: u8) {
        use std::io::Write as _;
        let _ = write!(output, ",{}={}", name as char, self as char);
    }
}

impl EchoValue for u32 {
    fn echo(self, output: &mut Vec<u8>, name: u8) {
        use std::io::Write as _;
        let _ = write!(output, ",{}={}", name as char, self);
    }
}

impl EchoValue for i32 {
    fn echo(self, output: &mut Vec<u8>, name: u8) {
        use std::io::Write as _;
        let _ = write!(output, ",{}={}", name as char, self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(control: &[u8]) -> Result<Command, Error> {
        let mut command = Command::default();
        command.parse(control)?;
        Ok(command)
    }

    #[test]
    fn parser_preserves_fields_and_rejects_conflicts() {
        let command = parse(b"a=T,i=42,s=2,v=3,f=24,p=7,C=1,z=-3,H=-4").unwrap();
        assert_eq!(command.a, b'T');
        assert_eq!(command.i, 42);
        assert_eq!(command.s, 2);
        assert_eq!(command.v, 3);
        assert_eq!(command.p, 7);
        assert_eq!(command.c_flag, 1);
        assert_eq!(command.z, -3);
        assert_eq!(command.h_offset, -4);
        assert!(parse(b"i=1,I=2").is_err());
        assert!(parse(b"a=t,q=3").is_err());
        assert!(parse(b"a=t,m=2").is_err());
        assert!(parse(b"a=q").is_err());
        assert!(parse(b"a=q,e=T,i=1").is_ok());
        assert!(parse(b"a=t,i=1,e=T").is_err());
        assert!(parse(b"a=t,x=-1").is_err());
        assert!(parse(b"a=t,=1").is_err());
        assert!(parse(b"a=t,bad").is_err());
        assert!(parse(b"a=t,R=1").is_ok());
        assert!(parse(b"a=t,unknown=1").is_err());
    }

    #[test]
    fn query_reply_echoes_supported_fields_in_wire_order() {
        let command = parse(b"a=q,i=31,e=T,C=1,U=1").unwrap();
        assert_eq!(command.a, b'q');
        let mut output = Vec::new();
        command.reply(&mut output, None);
        assert_eq!(output, b"\x1b_Gi=31,e=T,C=1,U=1;OK\x1b\\");
    }

    #[test]
    fn quiet_and_failure_reply_policy() {
        let command = parse(b"i=9,q=2").unwrap();
        let mut output = Vec::new();
        command.reply(&mut output, Some(Error::NoImage));
        assert!(output.is_empty());

        let command = parse(b"i=9,q=1").unwrap();
        output.clear();
        command.reply(&mut output, None);
        assert!(output.is_empty());
        command.reply(&mut output, Some(Error::NoImage));
        assert_eq!(output, b"\x1b_Gi=9;ENOENT:Image or frame not found\x1b\\");

        let command = parse(b"a=f,i=42,r=2").unwrap();
        output.clear();
        command.reply(&mut output, None);
        assert_eq!(output, b"\x1b_Gi=42,r=2;OK\x1b\\");
    }

    #[test]
    fn continuation_accepts_only_m_q_and_frame_marker() {
        assert!(Command::is_continuation(b"m=1,q=0", false));
        assert!(Command::is_continuation(b"", false));
        assert!(!Command::is_continuation(b"a=T,m=1", false));
        assert!(!Command::is_continuation(b"a=f,m=1", false));
        assert!(Command::is_continuation(b"a=f,m=1", true));
    }
}
