use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

pub(crate) const MAX_STATE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginState {
    Native {
        component: StateBytes,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        controller: Option<StateBytes>,
    },
    Parameters {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        program: Option<i32>,
        values: Vec<(u32, f64)>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateBytes(pub(crate) Vec<u8>);

impl Serialize for StateBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        const HEX: &[u8] = b"0123456789abcdef";
        let mut text = String::with_capacity(self.0.len() * 2);
        for &byte in &self.0 {
            text.push(char::from(HEX[(byte >> 4) as usize]));
            text.push(char::from(HEX[(byte & 15) as usize]));
        }
        serializer.serialize_str(&text)
    }
}

impl<'de> Deserialize<'de> for StateBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() > MAX_STATE_BYTES * 2 || !text.len().is_multiple_of(2) {
            return Err(de::Error::custom("Invalid plugin state size"));
        }
        let digit = |byte: u8| char::from(byte).to_digit(16).map(|digit| digit as u8);
        let bytes = text
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[high, low]| Some(digit(high)? << 4 | digit(low)?))
            .collect::<Option<Vec<_>>>();
        bytes
            .map(Self)
            .ok_or_else(|| de::Error::custom("Invalid plugin state data"))
    }
}
