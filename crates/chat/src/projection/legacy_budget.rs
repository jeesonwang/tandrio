use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use std::fmt;

const MAX_VALUE_DEPTH: usize = 128;
// The pinned serde_json version dispatches its private raw value form only
// when the first object key is this token.
const RAW_VALUE_KEY: &str = "$serde_json::private::RawValue";

#[derive(Debug)]
pub enum PreflightError {
    Budget,
    Json(serde_json::Error),
}

// No JSON strings or DOM nodes are materialized by this pass. The callback
// prepays cumulative estimates before allocating each new decoder's scratch,
// and finally before the caller starts to build its original serde_json DOM.
pub fn preflight(
    input: &[u8],
    limit: usize,
    admit: impl FnMut(usize) -> bool,
) -> Result<usize, PreflightError> {
    let mut meter = Meter {
        bytes: 0,
        limit,
        rejected: false,
        admit,
    };
    let result = meter.fragment(input, 0).and_then(|()| meter.fund());
    result.map(|()| meter.bytes).map_err(|error| {
        if meter.rejected {
            PreflightError::Budget
        } else {
            PreflightError::Json(error)
        }
    })
}

struct Meter<F> {
    bytes: usize,
    limit: usize,
    rejected: bool,
    admit: F,
}

impl<F: FnMut(usize) -> bool> Meter<F> {
    fn refuse<E: serde::de::Error>(&mut self) -> E {
        self.rejected = true;
        E::custom("projection parse budget exceeded")
    }

    fn account<E: serde::de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        match self
            .bytes
            .checked_add(bytes)
            .filter(|sum| *sum <= self.limit)
        {
            Some(sum) => {
                self.bytes = sum;
                Ok(())
            }
            None => Err(self.refuse()),
        }
    }

    fn fund(&mut self) -> Result<(), serde_json::Error> {
        if (self.admit)(self.bytes) {
            Ok(())
        } else {
            Err(self.refuse())
        }
    }

    fn fragment(&mut self, input: &[u8], depth: usize) -> Result<(), serde_json::Error> {
        if depth >= MAX_VALUE_DEPTH {
            return Err(self.refuse());
        }
        // Rust 1.88 Vec amortized growth can overlap old and new scratch;
        // the decoded UTF-8 cannot exceed the serialized fragment. Keep
        // additional space for serde_json's owned raw-string envelope and
        // for its diagnostic on a failed parse. Type diagnostics can also
        // debug-escape a string while the decoder scratch is live. Allow
        // room for escape expansion and geometric buffer growth in addition
        // to decoder scratch. Parent decoders stay charged.
        self.account(input.len().saturating_mul(16).saturating_add(256))?;
        self.fund()?;
        let mut decoder = serde_json::Deserializer::from_slice(input);
        ValueScan { meter: self, depth }.deserialize(&mut decoder)?;
        decoder.end()
    }

    fn object<E: serde::de::Error>(&mut self, fields: usize) -> Result<(), E> {
        // Rust 1.88 alloc::collections::btree has eleven key/value slots and
        // at most twelve boxed child edges per node. Allow two conservative
        // alignment margins, the parent pointer/index and node length.
        let node_bytes = 11 * (size_of::<String>() + size_of::<serde_json::Value>())
            + 16 * size_of::<usize>()
            + 4 * align_of::<serde_json::Value>();
        let nodes = match fields {
            0 => 0,
            1..=11 => 1,
            _ => 2 + fields.div_ceil(5),
        };
        let btree = nodes.saturating_mul(node_bytes);
        // The SDK also enables serde_json's preserve_order feature. Pinned
        // IndexMap 2.14 stores a dense Vec<Bucket> (hash/key/value), plus a
        // hashbrown table of usize indices and its control bytes. Include
        // old/new allocations at geometric growth and the control group pad.
        let ordered = if fields == 0 {
            0
        } else {
            let bucket = size_of::<u64>()
                + size_of::<String>()
                + size_of::<serde_json::Value>()
                + 2 * align_of::<serde_json::Value>();
            let entries = fields.max(4);
            let dense = entries.saturating_mul(3).saturating_mul(bucket);
            let table = entries
                .saturating_mul(8)
                .saturating_mul(size_of::<usize>() + 1)
                .saturating_add(128);
            dense.saturating_add(table)
        };
        // The row keeps its original object and can clone its payload and
        // typed identity. Account independent copies on either backend.
        self.account(btree.max(ordered).saturating_mul(4))
    }

    fn array<E: serde::de::Error>(&mut self, items: usize) -> Result<(), E> {
        if items == 0 {
            return Ok(());
        }
        let capacity = items.max(4).saturating_mul(3);
        self.account(
            capacity
                .saturating_mul(size_of::<serde_json::Value>())
                .saturating_mul(4),
        )
    }
}

struct ValueScan<'a, F> {
    meter: &'a mut Meter<F>,
    depth: usize,
}

impl<'de, F: FnMut(usize) -> bool> DeserializeSeed<'de> for ValueScan<'_, F> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        if self.depth >= MAX_VALUE_DEPTH {
            return Err(self.meter.refuse());
        }
        decoder.deserialize_any(self)
    }
}

impl<'de, F: FnMut(usize) -> bool> Visitor<'de> for ValueScan<'_, F> {
    type Value = ();

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("any valid JSON value")
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<(), E> {
        self.meter.account(value.len().saturating_mul(4))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<(), A::Error> {
        let mut count = 0usize;
        while sequence
            .next_element_seed(ValueScan {
                meter: &mut *self.meter,
                depth: self.depth + 1,
            })?
            .is_some()
        {
            count = count.saturating_add(1);
        }
        self.meter.array(count)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let Some(first) = map.next_key_seed(KeyScan(&mut *self.meter))? else {
            return Ok(());
        };
        if first {
            return map.next_value_seed(RawFragment {
                meter: self.meter,
                depth: self.depth + 1,
            });
        }
        let mut fields = 0usize;
        loop {
            fields = fields.saturating_add(1);
            map.next_value_seed(ValueScan {
                meter: &mut *self.meter,
                depth: self.depth + 1,
            })?;
            if map.next_key_seed(KeyScan(&mut *self.meter))?.is_none() {
                break;
            }
        }
        self.meter.object(fields)
    }
}

struct KeyScan<'a, F>(&'a mut Meter<F>);

impl<'de, F: FnMut(usize) -> bool> DeserializeSeed<'de> for KeyScan<'_, F> {
    type Value = bool;

    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<bool, D::Error> {
        decoder.deserialize_str(self)
    }
}

impl<'de, F: FnMut(usize) -> bool> Visitor<'de> for KeyScan<'_, F> {
    type Value = bool;

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("a string key")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<bool, E> {
        self.0.account(value.len().saturating_mul(4))?;
        Ok(value == RAW_VALUE_KEY)
    }
}

struct RawFragment<'a, F> {
    meter: &'a mut Meter<F>,
    depth: usize,
}

impl<'de, F: FnMut(usize) -> bool> DeserializeSeed<'de> for RawFragment<'_, F> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_str(self)
    }
}

impl<'de, F: FnMut(usize) -> bool> Visitor<'de> for RawFragment<'_, F> {
    type Value = ();

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("raw value")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<(), E> {
        self.meter
            .fragment(value.as_bytes(), self.depth)
            .map_err(E::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_is_funded_before_validating_and_collecting() {
        let input = br#"{"colors":["navy","coral"],"visible":true}"#;
        let mut charges = Vec::new();
        let bound = preflight(input, 16_384, |bytes| {
            charges.push(bytes);
            true
        })
        .unwrap();
        assert_eq!(charges.len(), 2);
        assert!(charges[0] >= input.len());
        assert_eq!(charges[1], bound);
        assert!(charges[1] > charges[0]);
        assert!(matches!(
            preflight(input, 16_384, |_| false),
            Err(PreflightError::Budget)
        ));
    }

    #[test]
    fn ordinary_equal_length_inputs_charge_actual_structure() {
        let scalar = br#"{"x":"12345"}"#;
        let array = br#"{"x":[1,2,3]}"#;
        assert_eq!(scalar.len(), array.len());
        let smaller = preflight(scalar, 65_536, |_| true).unwrap();
        let larger = preflight(array, 65_536, |_| true).unwrap();
        assert!(larger > smaller);
        assert!(matches!(
            preflight(array, smaller, |_| true),
            Err(PreflightError::Budget)
        ));
    }

    #[test]
    fn preserves_ordinary_syntax_rejection() {
        for bytes in [
            b"{\"a\": [1,]}".as_slice(),
            b"null true",
            b"[0, 2e999]",
            b"\"\\q\"",
        ] {
            let actual = serde_json::from_slice::<serde_json::Value>(bytes).unwrap_err();
            let Err(PreflightError::Json(observed)) = preflight(bytes, 65_536, |_| true) else {
                panic!("syntax error expected");
            };
            assert_eq!(actual.to_string(), observed.to_string());
        }
    }
}
