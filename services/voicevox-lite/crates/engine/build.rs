use std::{collections::HashSet, env, fs, path::PathBuf, str};

use sha2::{Digest, Sha256};

const CMUDICT_SHA256: &str = "81917843c7f44ce2b094ac63873c2c7a4cf802040792c455ba3ca406891c3d22";
const CMUDICT_REVISION: &str = "74790861f652b15e4ac49015a90074ad62a27690";

const VOWELS: &[&str] = &[
    "AA", "AE", "AH", "AO", "AW", "AY", "EH", "ER", "EY", "IH", "IY", "OW", "OY", "UH", "UW",
];

const PHONES: &[&str] = &[
    "AA", "AE", "AH", "AO", "AW", "AY", "EH", "ER", "EY", "IH", "IY", "OW", "OY", "UH", "UW", "B",
    "CH", "D", "DH", "F", "G", "HH", "JH", "K", "L", "M", "N", "NG", "P", "R", "S", "SH", "T",
    "TH", "V", "W", "Y", "Z", "ZH",
];

fn main() {
    println!("cargo:rerun-if-changed=data/cmudict.dict");
    println!("cargo:rerun-if-changed=data/mora_inventory.json");
    println!("cargo:rerun-if-changed=data/phonetic_weights.toml");
    println!("cargo:rerun-if-changed=data/prosody_profiles.toml");
    println!(
        "cargo:rerun-if-changed=../../vendor/voicevox_core/crates/voicevox_core/src/engine/mora_mappings.rs"
    );
    validate_mora_inventory();
    let data = std::fs::read("data/cmudict.dict").expect("CMUdict data is required");
    let digest = Sha256::digest(&data);
    let actual = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(actual, CMUDICT_SHA256, "CMUdict checksum mismatch");

    let text = str::from_utf8(&data).expect("CMUdict must be UTF-8");
    let mut words = HashSet::new();
    let mut pronunciations = HashSet::new();
    let mut non_vocalic_entries = 0;
    for (line_index, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() || line.starts_with(";;;") {
            continue;
        }
        let mut fields = line.split_whitespace();
        let raw_word = fields.next().expect("CMUdict entry must have a word");
        let (word, variant) = raw_word
            .strip_suffix(')')
            .and_then(|word| word.rsplit_once('('))
            .map(|(word, number)| {
                let variant = number.parse::<usize>().unwrap_or_else(|_| {
                    panic!("invalid CMUdict variant on line {}", line_index + 1)
                });
                assert!(
                    variant > 1,
                    "invalid CMUdict variant on line {}",
                    line_index + 1
                );
                (word, variant)
            })
            .unwrap_or((raw_word, 1));
        assert!(
            !word.is_empty(),
            "empty CMUdict word on line {}",
            line_index + 1
        );
        let word = word.to_ascii_lowercase();
        assert!(
            pronunciations.insert((word.clone(), variant)),
            "duplicate CMUdict word variant on line {}: {word}({variant})",
            line_index + 1
        );
        words.insert(word.clone());

        let mut has_vowel = false;
        let mut phone_count = 0;
        for phone in fields {
            phone_count += 1;
            let (symbol, stressed) = match phone.as_bytes().last() {
                Some(b'0' | b'1' | b'2') => (&phone[..phone.len() - 1], true),
                _ => (phone, false),
            };
            assert!(
                PHONES.contains(&symbol),
                "unknown CMUdict phoneme {phone:?} on line {}",
                line_index + 1
            );
            assert!(
                !stressed || VOWELS.contains(&symbol),
                "stress suffix on CMUdict consonant {phone:?} on line {}",
                line_index + 1
            );
            has_vowel |= VOWELS.contains(&symbol);
        }
        assert!(
            phone_count > 0,
            "empty CMUdict pronunciation on line {}",
            line_index + 1
        );
        if !has_vowel {
            non_vocalic_entries += 1;
        }
    }

    assert_eq!(words.len(), 126_052, "unexpected CMUdict vocabulary size");
    assert_eq!(
        pronunciations.len(),
        135_166,
        "unexpected CMUdict pronunciation count"
    );
    assert_eq!(
        non_vocalic_entries, 8,
        "unexpected CMUdict non-vocalic entry count"
    );
    println!("cargo:rustc-env=VOICEVOX_CMUDICT_REVISION={CMUDICT_REVISION}");

    let manifest = format!(
        "{{\n  \"source\": \"CMUdict\",\n  \"revision\": \"{CMUDICT_REVISION}\",\n  \"sha256\": \"{CMUDICT_SHA256}\",\n  \"vocabulary_count\": {},\n  \"pronunciation_count\": {},\n  \"non_vocalic_entries\": {non_vocalic_entries},\n  \"license\": \"CMUdict license; see licenses/text-to-phonemes/LICENSE-CMUDICT\"\n}}\n",
        words.len(),
        pronunciations.len()
    );
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo must set OUT_DIR"));
    fs::write(out_dir.join("cmudict-manifest.json"), manifest)
        .expect("failed to write CMUdict build manifest");
}

fn validate_mora_inventory() {
    let source_path = "../../vendor/voicevox_core/crates/voicevox_core/src/engine/mora_mappings.rs";
    let source =
        fs::read_to_string(source_path).expect("fixed VOICEVOX CORE mora mapping is required");
    let mut extracted = Vec::new();
    let mut pending: Option<(String, String)> = None;
    for line in source.lines() {
        let line = line.trim();
        if line.starts_with("#[mora_mappings(\"") {
            assert!(
                pending.is_none(),
                "CORE mora mapping attribute is missing a variant"
            );
            let values = line
                .split('\"')
                .skip(1)
                .step_by(2)
                .take(2)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(
                values.len(),
                2,
                "unexpected CORE mora mapping syntax: {line}"
            );
            pending = Some((values[0].clone(), values[1].clone()));
            continue;
        }
        if let Some((consonant, vowel)) = pending.take() {
            assert!(
                !line.is_empty() && !line.starts_with('#'),
                "CORE mora mapping variant is missing"
            );
            extracted.push(serde_json::json!({
                "text": line.trim_end_matches(',').trim(),
                "consonant": if consonant.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(consonant) },
                "vowel": vowel,
            }));
        }
    }
    assert!(
        pending.is_none(),
        "CORE mora mapping ended before its variant"
    );
    assert_eq!(extracted.len(), 144, "unexpected fixed CORE mora count");
    let inventory: serde_json::Value = serde_json::from_str(
        &fs::read_to_string("data/mora_inventory.json").expect("fixed mora inventory is required"),
    )
    .expect("mora inventory must be valid JSON");
    assert_eq!(
        inventory,
        serde_json::Value::Array(extracted),
        "mora_inventory.json differs from fixed VOICEVOX CORE"
    );
}
