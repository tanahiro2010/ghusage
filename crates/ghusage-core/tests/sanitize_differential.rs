//! Differential test between `sanitize_line` and its Lean model.
//!
//! `verification/lean/cases.txt` holds generated inputs with the output of
//! `sanitize_line`. This test keeps the file equal to the Rust behaviour and
//! `lake exe check` compares the model with it. Regenerate it with
//! `UPDATE_CASES=1 cargo test -p ghusage-core --test sanitize_differential`.

use std::fmt::Write as _;
use std::path::Path;

use ghusage_core::sanitize::sanitize_line;

// Every character the sanitizer tells apart, and the edges of its ranges.
const ALPHABET: &str = "\0\u{7}\u{8}\t\n\r\u{1b}\u{1f} #%()*+;0?@P[\\]X^_am~\u{7f}\u{80}\
     \u{90}\u{98}\u{9b}\u{9c}\u{9d}\u{9e}\u{9f}\u{a0}\u{61c}\u{200d}\u{200e}\u{200f}\u{2028}\
     \u{2029}\u{202a}\u{202e}\u{202f}\u{2065}\u{2066}\u{2069}\u{206a}\u{feff}日\u{1f680}";

fn hex(text: &str) -> String {
    let points: Vec<String> = text
        .chars()
        .map(|c| format!("{:x}", u32::from(c)))
        .collect();
    points.join(" ")
}

/// All inputs of up to two characters, then seeded random longer ones.
fn inputs() -> Vec<String> {
    let alphabet: Vec<char> = ALPHABET.chars().collect();
    let mut inputs = vec![String::new()];
    inputs.extend(alphabet.iter().map(ToString::to_string));
    for &a in &alphabet {
        inputs.extend(alphabet.iter().map(|&b| String::from_iter([a, b])));
    }
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |bound: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % bound as u64).expect("below a usize bound")
    };
    for _ in 0..2000 {
        let len = 3 + next(22);
        inputs.push((0..len).map(|_| alphabet[next(alphabet.len())]).collect());
    }
    inputs
}

#[test]
fn committed_cases_match_sanitize_line() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../verification/lean/cases.txt");
    let mut expected = String::new();
    for input in inputs() {
        let output = sanitize_line(&input);
        writeln!(expected, "{}>{}", hex(&input), hex(&output)).expect("writing to a String");
    }
    if std::env::var_os("UPDATE_CASES").is_some() {
        std::fs::write(&path, &expected).expect("write cases");
    }
    let committed = std::fs::read_to_string(&path).expect("read cases");
    assert!(
        committed.replace("\r\n", "\n") == expected,
        "cases.txt is stale; regenerate it and run `lake exe check`"
    );
}
