//! Numbers at the boundary between a program and its host.
//!
//! A program writes its messages with the runtime's encoder and the host
//! reads them with its JSON library, and the other way round. A float must
//! arrive as the float that was sent, in both directions, and an integer
//! and a float must stay what they are.

use prio_rt::{Value, wire};
use serde_json::Value as Json;

/// Floats of every magnitude, the same ones on every run.
fn floats() -> impl Iterator<Item = f64> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let random = std::iter::from_fn(move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        Some(f64::from_bits(state))
    })
    .take(100_000);
    [
        0.0,
        -0.0,
        0.1,
        0.30000000000000004,
        1.0,
        1e21,
        1e22,
        1e23,
        5e-324,
        2.2250738585072014e-308,
        1.7976931348623157e308,
        9007199254740993.0,
        1.0715660391465826e-75,
    ]
    .into_iter()
    .chain(random)
    .filter(|value| value.is_finite())
}

#[test]
fn the_host_reads_the_float_a_program_wrote() {
    for value in floats() {
        let mut text = String::new();
        wire::encode(&Value::Float(value), &mut text).unwrap();
        let read: Json = serde_json::from_str(&text).unwrap();
        assert!(read.is_f64(), "{text} was read as an integer");
        assert_eq!(
            read.as_f64().map(f64::to_bits),
            Some(value.to_bits()),
            "{text} was read as {read}"
        );
    }
}

#[test]
fn a_program_reads_the_float_the_host_wrote() {
    for value in floats() {
        let text = serde_json::to_string(&Json::from(value)).unwrap();
        match wire::decode(text.as_bytes()).unwrap() {
            Value::Float(read) => {
                assert_eq!(
                    read.to_bits(),
                    value.to_bits(),
                    "{text} was read as {read:?}"
                )
            }
            _ => panic!("{text} was not read as a float"),
        }
    }
}

#[test]
fn integers_stay_integers_in_both_directions() {
    for value in [0, 1, -1, i64::MAX, i64::MIN, 9007199254740993] {
        let mut text = String::new();
        wire::encode(&Value::Int(value), &mut text).unwrap();
        let read: Json = serde_json::from_str(&text).unwrap();
        assert_eq!(read.as_i64(), Some(value));
        assert!(!read.is_f64());
        let text = serde_json::to_string(&Json::from(value)).unwrap();
        assert!(
            matches!(wire::decode(text.as_bytes()).unwrap(), Value::Int(read) if read == value)
        );
    }
}
