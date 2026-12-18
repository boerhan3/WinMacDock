//! A small JSON reader, for the lists we fetch. Reading only; numbers are
//! kept as `f64`.

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    /// The value under `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(o) => o.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The items of an array (none for anything else).
    pub fn items(&self) -> &[Json] {
        match self {
            Json::Arr(a) => a,
            _ => &[],
        }
    }

    /// The text under `key`, or "" when there is none.
    pub fn text(&self, key: &str) -> &str {
        self.get(key).and_then(Json::str).unwrap_or("")
    }
}

/// Deepest nesting accepted.
const DEPTH: u32 = 64;

pub fn parse(text: &str) -> Option<Json> {
    let mut p = Parser { s: text.as_bytes(), at: 0 };
    let v = p.value(0)?;
    p.space();
    (p.at == p.s.len()).then_some(v)
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn space(&mut self) {
        while matches!(self.s.get(self.at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, word: &str) -> Option<()> {
        self.s[self.at..].starts_with(word.as_bytes()).then(|| self.at += word.len())
    }

    fn value(&mut self, depth: u32) -> Option<Json> {
        if depth > DEPTH {
            return None;
        }
        self.space();
        match *self.s.get(self.at)? {
            b'n' => self.eat("null").map(|_| Json::Null),
            b't' => self.eat("true").map(|_| Json::Bool(true)),
            b'f' => self.eat("false").map(|_| Json::Bool(false)),
            b'"' => self.string().map(Json::Str),
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                if self.eat("]").is_some() {
                    return Some(Json::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.space();
                    if self.eat(",").is_none() {
                        return self.eat("]").map(|_| Json::Arr(items));
                    }
                }
            }
            b'{' => {
                self.at += 1;
                let mut fields = Vec::new();
                self.space();
                if self.eat("}").is_some() {
                    return Some(Json::Obj(fields));
                }
                loop {
                    self.space();
                    let key = self.string()?;
                    self.space();
                    self.eat(":")?;
                    fields.push((key, self.value(depth + 1)?));
                    self.space();
                    if self.eat(",").is_none() {
                        return self.eat("}").map(|_| Json::Obj(fields));
                    }
                }
            }
            _ => {
                let from = self.at;
                while matches!(self.s.get(self.at), Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')) {
                    self.at += 1;
                }
                std::str::from_utf8(&self.s[from..self.at]).ok()?.parse().ok().map(Json::Num)
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let h = std::str::from_utf8(self.s.get(self.at..self.at + 4)?).ok()?;
        self.at += 4;
        u32::from_str_radix(h, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        self.eat("\"")?;
        let mut out = Vec::new();
        loop {
            let c = *self.s.get(self.at)?;
            self.at += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.s.get(self.at)?;
                    self.at += 1;
                    let ch = match e {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'u' => {
                            let mut code = self.hex4()?;
                            // Two halves of one character beyond the basic plane.
                            if (0xD800..0xDC00).contains(&code) && self.eat("\\u").is_some() {
                                let low = self.hex4()?;
                                code = 0x10000 + ((code - 0xD800) << 10) + low.checked_sub(0xDC00)?;
                            }
                            char::from_u32(code).unwrap_or('\u{fffd}')
                        }
                        b'"' | b'\\' | b'/' => e as char,
                        _ => return None,
                    };
                    out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                }
                _ => out.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_of_every_kind_are_read() {
        let j = parse(r#" { "a": [1, -2.5e1, true, false, null], "b": { "c": "x\n\"y\" \u00e9 \ud83d\ude00 \/" }, "d": [] , "e": {} } "#).unwrap();
        assert_eq!(j.get("a").unwrap().items(), &[Json::Num(1.0), Json::Num(-25.0), Json::Bool(true), Json::Bool(false), Json::Null]);
        assert_eq!(j.get("b").unwrap().text("c"), "x\n\"y\" é 😀 /");
        assert_eq!(j.get("d"), Some(&Json::Arr(vec![])));
        assert_eq!(j.get("e"), Some(&Json::Obj(vec![])));
        assert_eq!(j.text("missing"), "");
    }

    #[test]
    fn broken_text_is_refused() {
        for bad in ["", "{", "[1,]", "{\"a\" 1}", "\"open", "[1] 2", "{\"a\":}", "nul", "\"\\x\""] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        assert_eq!(parse(&"[".repeat(1000)), None);
    }
}
