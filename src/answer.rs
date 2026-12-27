//! What a service has answered.
//!
//! An answer is long, and the app has a use for a few words of it. `Answer`
//! leaves it as it came and only notes where everything is, so that nothing in
//! it is copied or gets memory of its own.

use anyhow::{Context, Result};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::simd::prelude::*;

pub(crate) struct Answer {
    json: String,
    /// The few texts that JSON writes in another way than they are.
    unescaped: String,
    /// Everything in its order. What is in a list or an object comes right
    /// after it. In an object, each value has its name before it.
    nodes: Vec<Node>,
}

#[derive(Clone, Copy)]
enum Node {
    Nothing,
    Truth(bool),
    Number(u32),
    /// Any other number, by the bytes of its `f64`. As such, it would make all
    /// of these larger.
    Decimal([u8; 8]),
    Text {
        start: u32,
        end: u32,
    },
    Unescaped {
        start: u32,
        end: u32,
    },
    /// With the place after everything in it.
    List {
        end: u32,
    },
    Object {
        end: u32,
    },
}

impl Answer {
    pub fn read(json: impl Into<Vec<u8>>) -> Result<Self> {
        let json = String::from_utf8(json.into())?;
        // This is why all places in it fit into so few bytes.
        u32::try_from(json.len()).context("no answer is this long")?;
        let mut reader = Reader {
            start: json.as_ptr().addr(),
            unescaped: String::new(),
            nodes: Vec::with_capacity(nodes_at_most(json.as_bytes())),
        };
        let mut parser = serde_json::Deserializer::from_str(&json);
        reader.deserialize(&mut parser)?;
        parser.end()?;
        let Reader {
            unescaped, nodes, ..
        } = reader;
        Ok(Self {
            json,
            unescaped,
            nodes,
        })
    }

    pub fn root(&self) -> At<'_> {
        At {
            answer: self,
            place: 0,
        }
    }

    fn text(&self, node: Node) -> Option<&str> {
        match node {
            Node::Text { start, end } => self.json.get(start as usize..end as usize),
            Node::Unescaped { start, end } => self.unescaped.get(start as usize..end as usize),
            _ => None,
        }
    }

    /// Where the next thing is after this one and everything in it.
    fn after(&self, place: usize) -> usize {
        match self.nodes[place] {
            Node::List { end } | Node::Object { end } => end as usize,
            _ => place + 1,
        }
    }
}

/// Everything but the first value comes after one of `,:[{`. Few of them are
/// part of a text, so this is hardly more than there is.
fn nodes_at_most(json: &[u8]) -> usize {
    let starts = |bytes: u8x32| {
        let is = |byte| bytes.simd_eq(u8x32::splat(byte));
        // Without this bit, `{` is `[`.
        let opens = (bytes | u8x32::splat(0x20)).simd_eq(u8x32::splat(b'{'));
        is(b',') | is(b':') | opens
    };
    let (blocks, rest) = json.as_chunks();
    let rest = starts(u8x32::load_or_default(rest));
    let mut count = 1 + rest.to_bitmask().count_ones() as usize;
    // This is as far as a byte can count.
    for blocks in blocks.chunks(255) {
        let mut counts = u8x32::splat(0);
        for block in blocks {
            let starts = starts(u8x32::from_array(*block));
            counts += starts.select(u8x32::splat(1), u8x32::splat(0));
        }
        count += usize::from(counts.cast::<u16>().reduce_sum());
    }
    count
}

/// What a service says in a test.
#[cfg(test)]
impl From<serde_json::Value> for Answer {
    fn from(json: serde_json::Value) -> Self {
        Self::read(json.to_string()).unwrap()
    }
}

/// Something in an answer.
#[derive(Clone, Copy)]
pub(crate) struct At<'a> {
    answer: &'a Answer,
    place: usize,
}

impl<'a> At<'a> {
    fn node(self) -> Node {
        self.answer.nodes[self.place]
    }

    pub fn text(self) -> Option<&'a str> {
        self.answer.text(self.node())
    }

    pub fn number(self) -> Option<u32> {
        match self.node() {
            Node::Number(number) => Some(number),
            _ => None,
        }
    }

    /// Any number, not only a small one without a fraction.
    pub fn decimal(self) -> Option<f64> {
        match self.node() {
            Node::Number(number) => Some(number.into()),
            Node::Decimal(bytes) => Some(f64::from_ne_bytes(bytes)),
            _ => None,
        }
    }

    pub fn truth(self) -> Option<bool> {
        match self.node() {
            Node::Truth(truth) => Some(truth),
            _ => None,
        }
    }

    /// The names and the values of an object.
    fn fields(self) -> impl Iterator<Item = (Node, At<'a>)> {
        let end = match self.node() {
            Node::Object { end } => end as usize,
            _ => 0,
        };
        let answer = self.answer;
        let mut next = self.place + 1;
        std::iter::from_fn(move || {
            (next < end).then(|| {
                let place = next + 1;
                let name = answer.nodes[next];
                next = answer.after(place);
                (name, At { answer, place })
            })
        })
    }

    pub fn values(self) -> impl Iterator<Item = At<'a>> {
        self.fields().map(|(_, value)| value)
    }

    pub fn get(self, name: &str) -> Option<At<'a>> {
        let mut fields = self.fields();
        fields.find_map(|(own, value)| (self.answer.text(own) == Some(name)).then_some(value))
    }

    /// Several steps at once, such as `runs/0/text`.
    pub fn at(self, path: &str) -> Option<At<'a>> {
        path.split('/').try_fold(self, |at, step| match at.node() {
            Node::List { .. } => at.items().iter().nth(step.parse().ok()?),
            _ => at.get(step),
        })
    }

    /// What is in this list, or nothing if it is not one.
    pub fn items(self) -> List<'a> {
        let end = match self.node() {
            Node::List { end } => end as usize,
            _ => self.place + 1,
        };
        List {
            answer: self.answer,
            start: self.place + 1,
            end,
        }
    }

    /// A list of nothing but this.
    pub fn alone(self) -> List<'a> {
        List {
            answer: self.answer,
            start: self.place,
            end: self.answer.after(self.place),
        }
    }

    /// The same for a list some steps away, which may not be there.
    pub fn list(self, path: &str) -> List<'a> {
        let none = List {
            answer: self.answer,
            start: 0,
            end: 0,
        };
        self.at(path).map_or(none, At::items)
    }

    /// An answer without any of what it was asked for still has the empty boxes
    /// around it.
    pub fn says_something(self) -> bool {
        match self.node() {
            Node::Object { .. } => self.values().any(At::says_something),
            Node::List { .. } => self.items().iter().any(At::says_something),
            _ => true,
        }
    }
}

/// Things that come one after the other.
#[derive(Clone, Copy)]
pub(crate) struct List<'a> {
    answer: &'a Answer,
    start: usize,
    end: usize,
}

impl<'a> List<'a> {
    pub fn is_empty(self) -> bool {
        self.start == self.end
    }

    pub fn iter(self) -> impl Iterator<Item = At<'a>> {
        let Self {
            answer,
            mut start,
            end,
        } = self;
        std::iter::from_fn(move || {
            (start < end).then(|| {
                let place = start;
                start = answer.after(place);
                At { answer, place }
            })
        })
    }

    pub fn first(self) -> Option<At<'a>> {
        self.iter().next()
    }

    /// The lists before, between and after the things that divide this one.
    pub fn split(self, divides: impl Fn(At<'a>) -> bool) -> impl Iterator<Item = List<'a>> {
        let mut rest = Some(self);
        std::iter::from_fn(move || {
            let list = rest?;
            let divider = list.iter().find(|at| divides(*at)).map(|at| at.place);
            rest = divider.map(|place| List {
                start: list.answer.after(place),
                ..list
            });
            Some(List {
                end: divider.unwrap_or(list.end),
                ..list
            })
        })
    }
}

/// Goes through an answer once, from its first to its last byte.
struct Reader {
    /// The address of the first one.
    start: usize,
    unescaped: String,
    nodes: Vec<Node>,
}

impl<'de> DeserializeSeed<'de> for &mut Reader {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, json: D) -> Result<(), D::Error> {
        json.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &mut Reader {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        self.nodes.push(Node::Nothing);
        Ok(())
    }

    fn visit_bool<E>(self, truth: bool) -> Result<(), E> {
        self.nodes.push(Node::Truth(truth));
        Ok(())
    }

    fn visit_u64<E>(self, number: u64) -> Result<(), E> {
        let decimal = |_| Node::Decimal((number as f64).to_ne_bytes());
        let number = u32::try_from(number).map_or_else(decimal, Node::Number);
        self.nodes.push(number);
        Ok(())
    }

    fn visit_i64<E>(self, number: i64) -> Result<(), E> {
        let decimal = (number as f64).to_ne_bytes();
        self.nodes.push(Node::Decimal(decimal));
        Ok(())
    }

    fn visit_f64<E>(self, number: f64) -> Result<(), E> {
        self.nodes.push(Node::Decimal(number.to_ne_bytes()));
        Ok(())
    }

    fn visit_borrowed_str<E>(self, text: &'de str) -> Result<(), E> {
        let start = text.as_ptr().addr() - self.start;
        self.nodes.push(Node::Text {
            start: start as u32,
            end: (start + text.len()) as u32,
        });
        Ok(())
    }

    fn visit_str<E>(self, text: &str) -> Result<(), E> {
        let start = self.unescaped.len();
        self.unescaped.push_str(text);
        self.nodes.push(Node::Unescaped {
            start: start as u32,
            end: self.unescaped.len() as u32,
        });
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        let place = self.nodes.len();
        self.nodes.push(Node::Nothing);
        while items.next_element_seed(&mut *self)?.is_some() {}
        let end = self.nodes.len() as u32;
        self.nodes[place] = Node::List { end };
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        let place = self.nodes.len();
        self.nodes.push(Node::Nothing);
        while fields.next_key_seed(&mut *self)?.is_some() {
            fields.next_value_seed(&mut *self)?;
        }
        let end = self.nodes.len() as u32;
        self.nodes[place] = Node::Object { end };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_found_where_it_is() {
        let json = r#" {"a": {"b": [[], {"c": "x"}, "é", 7, true, {}]}, "a\"": "\u00e9 \n",
            "d": null, "e": -1.5, "f": 4294967296, "g": -2, "": [[1, 2], [3]]} "#;
        let answer = Answer::read(json).unwrap();
        let at = |path| answer.root().at(path);
        assert_eq!(at("a/b/1/c").unwrap().text(), Some("x"));
        assert_eq!(at("a/b/2").unwrap().text(), Some("é"));
        assert_eq!(at("a/b/3").unwrap().number(), Some(7));
        assert_eq!(at("a/b/4").unwrap().truth(), Some(true));
        assert_eq!(at("a\"").unwrap().text(), Some("é \n"));
        assert_eq!(at("/1/0").unwrap().number(), Some(3));
        for nowhere in ["b", "a/b/6", "a/b/-1", "a/b/x", "a/b/2/0", "a/b/0/0", "d/x"] {
            assert!(at(nowhere).is_none(), "{nowhere}");
        }
        for other in ["d", "e", "f", "g", "a"] {
            let other = at(other).unwrap();
            assert!(other.text().is_none() && other.number().is_none());
        }
        let decimals = ["d", "e", "f", "g", "a/b/3"].map(|path| at(path).unwrap().decimal());
        let numbers = [-1.5, 4_294_967_296.0, -2.0, 7.0];
        assert_eq!(decimals[1..], numbers.map(Some));
        assert_eq!(decimals[0], None);
        assert_eq!(size_of::<Node>(), 12);
        let list = answer.root().list("a/b");
        assert_eq!((list.iter().count(), list.is_empty()), (6, false));
        assert!(answer.root().list("a").is_empty() && answer.root().list("x").is_empty());
        assert!(answer.root().list("a/b/0").first().is_none());
        assert_eq!(answer.root().values().count(), 7);
    }

    #[test]
    fn there_is_room_for_everything_from_the_start() {
        let part = r#"[{"a, b: [c]":{"d":[]}},["é",-1.5,null]],"#;
        let json: Vec<u8> = part.bytes().cycle().take(20_000).collect();
        for len in (0..100).chain([255 * 32 - 1, 255 * 32, 20_000]) {
            let json = &json[..len];
            let starts = json.iter().filter(|byte| b",:[{".contains(byte));
            assert_eq!(nodes_at_most(json), 1 + starts.count(), "{len}");
        }
        for json in ["7", "{}", "[[], []]", &format!("[{}0]", part.repeat(9))] {
            let answer = Answer::read(json).unwrap();
            assert!(answer.nodes.len() <= nodes_at_most(json.as_bytes()));
        }
    }

    #[test]
    fn a_list_is_divided_like_a_line_of_words() {
        for line in ["a.bc.d", ".a..b", "a.", ".", "", "abc"] {
            let runs: Vec<_> = line.chars().map(String::from).collect();
            let answer = Answer::read(serde_json::to_vec(&runs).unwrap()).unwrap();
            let parts = answer.root().items().split(|at| at.text() == Some("."));
            let part = |part: List| part.iter().filter_map(At::text).collect::<String>();
            assert!(parts.map(part).eq(line.split('.')), "{line}");
        }
    }

    #[test]
    fn an_empty_answer_is_told_from_one_with_results() {
        let says = |json: &str| Answer::read(json).unwrap().root().says_something();
        assert!(!says("{}"));
        assert!(!says(
            r#"{"contents": {"tabs": [{"content": {"contents": [{}]}}, {}]}}"#
        ));
        assert!(says(
            r#"{"contents": {"tabs": [{}, {"videoId": "3mheNafgN80"}]}}"#
        ));
        assert!(says(r#"{"contents": [null]}"#));
    }

    #[test]
    fn what_is_not_json_is_refused() {
        for json in ["", "{", "{} {}", "[1,]", "<html>", "\"\u{1}\""] {
            assert!(Answer::read(json).is_err(), "{json}");
        }
        assert!(Answer::read(b"\"\xff\"".to_vec()).is_err());
    }
}
