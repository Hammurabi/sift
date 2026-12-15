//! Input from benchmarks/tokenizers.py --reference, no corpus on disk.
use anyhow::{ensure, Result};
use std::io::{self, BufRead};

fn main() -> Result<()> {
    let mut fields = 0;
    let mut tokens = 0;
    for row in io::stdin().lock().lines() {
        let (text, expected): (String, Vec<u32>) = serde_json::from_str(&row?)?;
        let native = sift::tokens::base_encode(&text);
        ensure!(native == expected, "ordinary Qwen4 mismatch at record {}", fields + 1);
        fields += 1;
        tokens += expected.len();
    }
    ensure!(fields == 10_000 + 4096 * 3, "incomplete reference stream");
    println!("Qwen4 parity passed for {fields} fields and {tokens} tokens");
    Ok(())
}
