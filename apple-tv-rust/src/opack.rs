// Wire reference: pyatv 0.17, support/opack.py.
use crate::Result;

#[derive(Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(u64),
    Scalar(u8, Vec<u8>),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    Map(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Map(items) => items
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, item)| item),
            _ => None,
        }
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    pub fn number(&self) -> Option<u64> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

pub fn map(fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Map(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

pub fn text(value: impl Into<String>) -> Value {
    Value::Text(value.into())
}

fn length(output: &mut Vec<u8>, size: usize, short: u8, long: u8) -> Result<()> {
    if size <= 32 {
        output.push(short + size as u8);
    } else if let Ok(size) = u8::try_from(size) {
        output.extend([long, size]);
    } else {
        let size = u16::try_from(size).map_err(|_| "OPACK field exceeds length limit")?;
        output.push(long + 1);
        output.extend(size.to_le_bytes());
    }
    Ok(())
}

fn write(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Null => out.push(4),
        Value::Bool(value) => out.push(if *value { 1 } else { 2 }),
        Value::Number(number) => {
            if *number < 40 {
                out.push(8 + *number as u8);
            } else {
                let bytes = number.to_le_bytes();
                let width: usize = if u8::try_from(*number).is_ok() {
                    1
                } else if u16::try_from(*number).is_ok() {
                    2
                } else if u32::try_from(*number).is_ok() {
                    4
                } else {
                    8
                };
                out.push(0x30 + width.trailing_zeros() as u8);
                out.extend(&bytes[..width]);
            }
        }
        Value::Text(text) => {
            length(out, text.len(), 0x40, 0x61)?;
            out.extend(text.as_bytes());
        }
        Value::Bytes(bytes) => {
            length(out, bytes.len(), 0x70, 0x91)?;
            out.extend(bytes);
        }
        Value::Map(fields) => {
            out.push(0xe0 + fields.len().min(15) as u8);
            for (key, value) in fields {
                write(&text(key), out)?;
                write(value, out)?;
            }
            if fields.len() >= 15 {
                out.push(3);
            }
        }
        Value::Scalar(_, _) | Value::Array(_) => return Err("unsupported outgoing OPACK value"),
    }
    Ok(())
}

pub fn encode(value: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    write(value, &mut out)?;
    Ok(out)
}

struct Reader<'a> {
    input: &'a [u8],
    references: Vec<Value>,
}

impl Reader<'_> {
    fn take(&mut self, count: usize) -> Result<&[u8]> {
        let Some((value, rest)) = self.input.split_at_checked(count) else {
            return Err("truncated OPACK object");
        };
        self.input = rest;
        Ok(value)
    }

    fn integer(&mut self, width: usize) -> Result<u64> {
        let mut word = [0; 8];
        word[..width].copy_from_slice(self.take(width)?);
        Ok(u64::from_le_bytes(word))
    }

    fn collection(
        &mut self,
        count: usize,
        depth: u8,
        mut add: impl FnMut(&mut Self, u8) -> Result<()>,
    ) -> Result<()> {
        if count == 15 {
            while self.input.first() != Some(&3) {
                add(self, depth + 1)?;
            }
            self.take(1)?;
        } else {
            for _ in 0..count {
                add(self, depth + 1)?;
            }
        }
        Ok(())
    }

    fn object(&mut self, depth: u8) -> Result<Value> {
        if depth >= 16 {
            return Err("OPACK nesting limit exceeded");
        }
        let tag = self.take(1)?[0];
        let value = match tag {
            1 | 2 => return Ok(Value::Bool(tag == 1)),
            4 => return Ok(Value::Null),
            5 | 6 | 0x35 | 0x36 => {
                let width = match tag {
                    5 => 16,
                    0x35 => 4,
                    _ => 8,
                };
                Value::Scalar(tag, self.take(width)?.to_vec())
            }
            8..=0x2f => return Ok(Value::Number(u64::from(tag - 8))),
            0x30..=0x33 => Value::Number(self.integer(1 << (tag - 0x30))?),
            0x40..=0x64 => {
                let len = if tag <= 0x60 {
                    usize::from(tag - 0x40)
                } else {
                    self.integer(usize::from(tag - 0x60))? as usize
                };
                let text =
                    std::str::from_utf8(self.take(len)?).map_err(|_| "invalid OPACK string")?;
                Value::Text(text.into())
            }
            0x70..=0x94 => {
                let len = if tag <= 0x90 {
                    usize::from(tag - 0x70)
                } else {
                    self.integer(1 << (tag - 0x91))?
                        .try_into()
                        .map_err(|_| "OPACK bytes length overflow")?
                };
                Value::Bytes(self.take(len)?.to_vec())
            }
            0xa0..=0xc4 => {
                let index: usize = if tag <= 0xc0 {
                    usize::from(tag - 0xa0)
                } else {
                    self.integer(usize::from(tag - 0xc0))? as usize
                };
                return self
                    .references
                    .get(index)
                    .cloned()
                    .ok_or("unknown OPACK reference");
            }
            0xd0..=0xdf => {
                let mut values = Vec::new();
                self.collection(usize::from(tag & 15), depth, |reader, depth| {
                    values.push(reader.object(depth)?);
                    Ok(())
                })?;
                return Ok(Value::Array(values));
            }
            0xe0..=0xef => {
                let mut fields = Vec::new();
                self.collection(usize::from(tag & 15), depth, |reader, depth| {
                    let Value::Text(key) = reader.object(depth)? else {
                        return Err("invalid OPACK dictionary key");
                    };
                    fields.push((key, reader.object(depth)?));
                    Ok(())
                })?;
                return Ok(Value::Map(fields));
            }
            _ => return Err("unrecognized OPACK tag"),
        };
        if !self.references.contains(&value) {
            self.references.push(value.clone());
        }
        Ok(value)
    }
}

pub fn decode(input: &[u8]) -> Result<Value> {
    let mut reader = Reader {
        input,
        references: Vec::new(),
    };
    let value = reader.object(0)?;
    if !reader.input.is_empty() {
        return Err("extra data after OPACK message");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decodes_repeated_value_reference_and_rejects_truncated_values() {
        let frame = [0xe2, 0x41, b'a', 0x41, b'x', 0x41, b'b', 0xa1];
        let message = decode(&frame).unwrap();
        assert_eq!(message.get("a").and_then(Value::text), Some("x"));
        assert_eq!(message.get("b").and_then(Value::text), Some("x"));
        assert!(decode(&frame[..frame.len() - 1]).is_err());
    }
}
