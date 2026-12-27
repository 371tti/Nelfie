use std::{collections::HashMap, ops::Range, sync::OnceLock};

use anyhow::Context as _;
use haqumei::{PitchAccent, ProsodicPhoneme, WordPhonemeProsody};
use serde_json::{Value, json};
use text_to_phonemes::G2p;
use unicode_normalization::UnicodeNormalization;
use voicevox_core::AccentPhrase;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontendBackend {
    Legacy,
    Haqumei,
}

impl FrontendBackend {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "legacy" => Some(Self::Legacy),
            "haqumei" => Some(Self::Haqumei),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Haqumei => "haqumei",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EnglishMode {
    Legacy,
    Off,
    Kana,
    NaturalV1,
    NaturalV2,
    NaturalV3,
    NaturalV4,
    NaturalV5,
}

impl EnglishMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "legacy" => Some(Self::Legacy),
            "off" => Some(Self::Off),
            "kana" => Some(Self::Kana),
            "natural_v1" => Some(Self::NaturalV1),
            "natural_v2" => Some(Self::NaturalV2),
            "natural_v3" => Some(Self::NaturalV3),
            "natural_v4" => Some(Self::NaturalV4),
            "natural_v5" => Some(Self::NaturalV5),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Off => "off",
            Self::Kana => "kana",
            Self::NaturalV1 => "natural_v1",
            Self::NaturalV2 => "natural_v2",
            Self::NaturalV3 => "natural_v3",
            Self::NaturalV4 => "natural_v4",
            Self::NaturalV5 => "natural_v5",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PronunciationProfile {
    Natural,
    Phonetic,
}

impl PronunciationProfile {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "natural" => Some(Self::Natural),
            "phonetic" => Some(Self::Phonetic),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Natural => "natural",
            Self::Phonetic => "phonetic",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FrontendDefaults {
    pub backend: FrontendBackend,
    pub legacy_english_mode: EnglishMode,
    pub haqumei_english_mode: EnglishMode,
}

impl Default for FrontendDefaults {
    fn default() -> Self {
        Self {
            backend: FrontendBackend::Legacy,
            legacy_english_mode: EnglishMode::Legacy,
            haqumei_english_mode: EnglishMode::NaturalV1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct EnglishOverride {
    pub kana: String,
    pub plan: Option<Vec<MoraPlan>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoraRole {
    InsertedCluster,
    InsertedFinal,
    InsertedOnset,
    InsertedCoda,
    Nucleus,
    ReducedNucleus,
    GlideTail,
    LengthTail,
    SpecialNasal,
    SpecialClosure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stress {
    Primary,
    Secondary,
    Unstressed,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct MoraPlan {
    pub text: String,
    pub consonant: Option<&'static str>,
    pub vowel: Option<&'static str>,
    pub role: MoraRole,
    pub stress: Stress,
    pub nucleus_id: Option<usize>,
    pub syllable_id: usize,
    pub nucleus_phone: Option<String>,
    pub rule_id: String,
    pub phone_range: Option<Range<usize>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PronunciationSource {
    UserDictionary,
    TechnicalOverride,
    CmuDictionary,
    CmuIdentifierParts,
    Derived,
    OovModel,
    SpellingFallback,
}

impl PronunciationSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserDictionary => "user_dictionary",
            Self::TechnicalOverride => "technical_override",
            Self::CmuDictionary => "cmudict",
            Self::CmuIdentifierParts => "cmudict_identifier_parts",
            Self::Derived => "derived",
            Self::OovModel => "oov_g2p",
            Self::SpellingFallback => "spelling_fallback",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedPronunciation {
    pub kana: String,
    pub plan: Option<Vec<MoraPlan>>,
    pub source: PronunciationSource,
    pub variant_index: usize,
    pub ambiguous: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Phone {
    pub(super) symbol: String,
    pub(super) stress: Stress,
    pub(super) index: usize,
}

static G2P: OnceLock<G2p> = OnceLock::new();
static CMU_LEXICON: OnceLock<HashMap<String, Vec<Vec<String>>>> = OnceLock::new();

const CMUDICT: &str = include_str!("../data/cmudict.dict");
const CMUDICT_REVISION: &str = env!("VOICEVOX_CMUDICT_REVISION");

fn cmu_lexicon() -> &'static HashMap<String, Vec<Vec<String>>> {
    CMU_LEXICON.get_or_init(|| {
        let mut lexicon = HashMap::<String, Vec<(usize, Vec<String>)>>::new();
        for line in CMUDICT.lines() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() || line.starts_with(";;;") {
                continue;
            }
            let Some((word, phones)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            let (word, variant) = word
                .strip_suffix(')')
                .and_then(|word| word.rsplit_once('('))
                .and_then(|(word, number)| {
                    number.parse::<usize>().ok().map(|number| (word, number))
                })
                .unwrap_or((word, 1));
            let phones = phones
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if phones.is_empty() {
                continue;
            }
            lexicon
                .entry(word.to_ascii_lowercase())
                .or_default()
                .push((variant, phones));
        }

        lexicon
            .into_iter()
            .map(|(word, mut variants)| {
                variants.sort_by_key(|(variant, _)| *variant);
                (
                    word,
                    variants.into_iter().map(|(_, phones)| phones).collect(),
                )
            })
            .collect()
    })
}

pub fn g2p() -> &'static G2p {
    G2P.get_or_init(G2p::new)
}

pub fn cmudict_revision() -> &'static str {
    CMUDICT_REVISION
}

pub fn load_user_dictionary(text: &str) -> anyhow::Result<HashMap<String, EnglishOverride>> {
    let mut dictionary = HashMap::new();
    for (line_index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields = line.splitn(3, '\t').collect::<Vec<_>>();
        anyhow::ensure!(
            fields.len() == 3,
            "English dictionary line {} must contain key, type, and value separated by tabs",
            line_index + 1
        );
        let key = normalize_english_word(fields[0].trim()).to_lowercase();
        anyhow::ensure!(
            !key.is_empty(),
            "English dictionary key is empty on line {}",
            line_index + 1
        );
        let value = match fields[1].trim() {
            "kana" => EnglishOverride {
                kana: fields[2].trim().to_owned(),
                plan: None,
            },
            "plan" => {
                let plan = parse_plan_override(fields[2].trim()).with_context(|| {
                    format!("invalid English plan on dictionary line {}", line_index + 1)
                })?;
                EnglishOverride {
                    kana: plan.iter().map(|mora| mora.text.as_str()).collect(),
                    plan: Some(plan),
                }
            }
            other => anyhow::bail!(
                "unsupported English dictionary entry type {other:?} on line {}",
                line_index + 1
            ),
        };
        anyhow::ensure!(
            !value.kana.is_empty(),
            "English dictionary reading is empty on line {}",
            line_index + 1
        );
        dictionary.insert(key, value);
    }
    Ok(dictionary)
}

fn parse_plan_override(value: &str) -> anyhow::Result<Vec<MoraPlan>> {
    let mut next_nucleus = 0;
    let mut current_nucleus = None;
    value
        .split(',')
        .map(|entry| {
            let fields = entry.split(':').collect::<Vec<_>>();
            anyhow::ensure!(
                (2..=3).contains(&fields.len()),
                "expected text:role[:stress]"
            );
            let role = match fields[1] {
                "InsertedCluster" => MoraRole::InsertedCluster,
                "InsertedFinal" => MoraRole::InsertedFinal,
                "InsertedOnset" => MoraRole::InsertedOnset,
                "InsertedCoda" => MoraRole::InsertedCoda,
                "Nucleus" => MoraRole::Nucleus,
                "ReducedNucleus" => MoraRole::ReducedNucleus,
                "GlideTail" => MoraRole::GlideTail,
                "LengthTail" => MoraRole::LengthTail,
                "SpecialNasal" => MoraRole::SpecialNasal,
                "SpecialClosure" => MoraRole::SpecialClosure,
                other => anyhow::bail!("unknown mora role {other:?}"),
            };
            let stress = match fields.get(2).copied().unwrap_or("Unknown") {
                "Primary" => Stress::Primary,
                "Secondary" => Stress::Secondary,
                "Unstressed" => Stress::Unstressed,
                "Unknown" => Stress::Unknown,
                other => anyhow::bail!("unknown stress {other:?}"),
            };
            anyhow::ensure!(!fields[0].is_empty(), "mora text is empty");
            let (consonant, vowel) =
                core_phoneme_for_kana(fields[0]).context("mora text is not a legal CORE mora")?;
            if matches!(role, MoraRole::Nucleus | MoraRole::ReducedNucleus) {
                current_nucleus = Some(next_nucleus);
                next_nucleus += 1;
            }
            Ok(MoraPlan {
                text: fields[0].to_owned(),
                consonant,
                vowel: Some(vowel),
                role,
                stress,
                nucleus_id: matches!(
                    role,
                    MoraRole::Nucleus
                        | MoraRole::ReducedNucleus
                        | MoraRole::GlideTail
                        | MoraRole::LengthTail
                )
                .then_some(current_nucleus)
                .flatten(),
                syllable_id: current_nucleus.unwrap_or_default(),
                nucleus_phone: None,
                rule_id: "user_dictionary_override".to_owned(),
                phone_range: None,
            })
        })
        .collect()
}

pub fn english_spans(text: &str) -> Vec<Range<usize>> {
    let chars = text.char_indices().collect::<Vec<_>>();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let (start, first) = chars[index];
        if !is_english_alphanumeric(first) {
            index += 1;
            continue;
        }
        let mut has_letter = is_english_letter(first);
        let mut end = start + first.len_utf8();
        index += 1;
        while index < chars.len() {
            let (byte, character) = chars[index];
            if is_english_alphanumeric(character) {
                has_letter |= is_english_letter(character);
                end = byte + character.len_utf8();
                index += 1;
            } else if is_word_joiner(character)
                && chars
                    .get(index + 1)
                    .is_some_and(|(_, next)| is_english_alphanumeric(*next))
            {
                end = byte + character.len_utf8();
                index += 1;
            } else {
                break;
            }
        }
        if has_letter {
            spans.push(start..end);
        }
    }
    spans
}

fn is_english_letter(character: char) -> bool {
    character.is_ascii_alphabetic()
        || character
            .to_string()
            .nfkc()
            .any(|normalized| normalized.is_ascii_alphabetic())
}

fn is_english_alphanumeric(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || character
            .to_string()
            .nfkc()
            .any(|normalized| normalized.is_ascii_alphanumeric())
}

fn is_word_joiner(character: char) -> bool {
    matches!(
        character,
        '_' | '-'
            | '\''
            | '\u{2019}'
            | '\u{02bc}'
            | '\u{2010}'
            | '\u{2011}'
            | '\u{2212}'
            | '\u{ff0d}'
    )
}

pub fn normalize_english_word(word: &str) -> String {
    word.nfkc()
        .map(|character| match character as u32 {
            0xFF10..=0xFF19 => char::from_u32(character as u32 - 0xFF10 + u32::from(b'0')).unwrap(),
            0xFF21..=0xFF3A => char::from_u32(character as u32 - 0xFF21 + u32::from(b'A')).unwrap(),
            0xFF41..=0xFF5A => char::from_u32(character as u32 - 0xFF41 + u32::from(b'a')).unwrap(),
            0x2019 | 0x02BC => '\'',
            0x2010 | 0x2011 | 0x2212 | 0xFF0D => '-',
            _ => character,
        })
        .collect()
}

pub fn resolve_word(
    word: &str,
    user_dictionary: &HashMap<String, EnglishOverride>,
    preferred_variant: Option<usize>,
    natural_v2: bool,
) -> ResolvedPronunciation {
    resolve_word_with_profile(word, user_dictionary, preferred_variant, natural_v2, None)
}

pub fn resolve_word_v3(
    word: &str,
    user_dictionary: &HashMap<String, EnglishOverride>,
    preferred_variant: Option<usize>,
    profile: PronunciationProfile,
) -> ResolvedPronunciation {
    resolve_word_with_profile(
        word,
        user_dictionary,
        preferred_variant,
        true,
        Some(profile),
    )
}

fn resolve_word_with_profile(
    word: &str,
    user_dictionary: &HashMap<String, EnglishOverride>,
    preferred_variant: Option<usize>,
    natural_v2: bool,
    v3_profile: Option<PronunciationProfile>,
) -> ResolvedPronunciation {
    let word = normalize_english_word(word);
    let key = word.to_lowercase();
    if word.chars().count() > 128 {
        return spelling_fallback(&word);
    }
    if let Some(entry) = user_dictionary.get(&key) {
        return ResolvedPronunciation {
            kana: entry.kana.clone(),
            plan: entry.plan.clone(),
            source: PronunciationSource::UserDictionary,
            variant_index: 0,
            ambiguous: false,
        };
    }
    if !natural_v2 && let Some(kana) = technical_override(&key) {
        return ResolvedPronunciation {
            kana: kana.to_owned(),
            plan: None,
            source: PronunciationSource::TechnicalOverride,
            variant_index: 0,
            ambiguous: false,
        };
    }

    if let Some(pronunciation) = resolve_cmu(&key, preferred_variant, natural_v2, v3_profile) {
        return pronunciation;
    }
    if let Some(parts) = split_identifier(&word)
        && parts.len() > 1
    {
        let combined = parts
            .into_iter()
            .map(|part| {
                if part.bytes().all(|byte| byte.is_ascii_digit()) {
                    spell_digits(part)
                } else {
                    resolve_component(part, user_dictionary, natural_v2, v3_profile)
                }
            })
            .collect::<Vec<_>>();
        if combined.iter().all(|part| !part.kana.is_empty()) {
            let ambiguous = combined.iter().any(|part| part.ambiguous);
            let kana = combined.iter().map(|part| part.kana.as_str()).collect();
            let all_have_plan = combined.iter().all(|part| part.plan.is_some());
            let all_have_phone_ranges = all_have_plan
                && combined.iter().all(|part| {
                    part.plan
                        .as_ref()
                        .is_some_and(|plan| plan.iter().all(|mora| mora.phone_range.is_some()))
                });
            let plan = combine_plans(combined, all_have_plan, all_have_phone_ranges, natural_v2);
            return ResolvedPronunciation {
                kana,
                plan,
                source: PronunciationSource::CmuIdentifierParts,
                variant_index: 0,
                ambiguous,
            };
        }
    }

    if let Some(parts) = split_known_compound(&key, user_dictionary, natural_v2) {
        let combined = parts
            .into_iter()
            .map(|part| resolve_component(part, user_dictionary, natural_v2, v3_profile))
            .collect::<Vec<_>>();
        if combined.iter().all(|part| !part.kana.is_empty()) {
            let ambiguous = combined.iter().any(|part| part.ambiguous);
            let kana = combined.iter().map(|part| part.kana.as_str()).collect();
            let all_have_plan = combined.iter().all(|part| part.plan.is_some());
            let all_have_phone_ranges = all_have_plan
                && combined.iter().all(|part| {
                    part.plan
                        .as_ref()
                        .is_some_and(|plan| plan.iter().all(|mora| mora.phone_range.is_some()))
                });
            let plan = combine_plans(combined, all_have_plan, all_have_phone_ranges, natural_v2);
            return ResolvedPronunciation {
                kana,
                plan,
                source: PronunciationSource::CmuIdentifierParts,
                variant_index: 0,
                ambiguous,
            };
        }
    }

    if let Some(pronunciation) = resolve_inflection(&word, natural_v2, v3_profile) {
        return pronunciation;
    }

    if !natural_v2 && should_spell_acronym(&word) {
        return spelling_fallback(&word);
    }

    resolve_oov_or_spelling(&word, &key, g2p(), natural_v2, v3_profile)
}

fn resolve_component(
    word: &str,
    user_dictionary: &HashMap<String, EnglishOverride>,
    natural_v2: bool,
    v3_profile: Option<PronunciationProfile>,
) -> ResolvedPronunciation {
    let key = normalize_english_word(word).to_lowercase();
    if let Some(entry) = user_dictionary.get(&key) {
        return ResolvedPronunciation {
            kana: entry.kana.clone(),
            plan: entry.plan.clone(),
            source: PronunciationSource::UserDictionary,
            variant_index: 0,
            ambiguous: false,
        };
    }
    if !natural_v2 && let Some(kana) = technical_override(&key) {
        return ResolvedPronunciation {
            kana: kana.to_owned(),
            plan: None,
            source: PronunciationSource::TechnicalOverride,
            variant_index: 0,
            ambiguous: false,
        };
    }
    if let Some(pronunciation) = resolve_cmu(&key, None, natural_v2, v3_profile) {
        return pronunciation;
    }
    if let Some(pronunciation) = resolve_inflection(&key, natural_v2, v3_profile) {
        return pronunciation;
    }
    if !natural_v2 && should_spell_acronym(word) {
        return spelling_fallback(word);
    }
    resolve_oov_or_spelling(word, &key, g2p(), natural_v2, v3_profile)
}

fn should_spell_acronym(word: &str) -> bool {
    word.bytes().all(|byte| byte.is_ascii_uppercase())
        && word.len() <= 6
        && !word
            .bytes()
            .any(|byte| matches!(byte.to_ascii_lowercase(), b'a' | b'e' | b'i' | b'o' | b'u'))
}

fn combine_plans(
    parts: Vec<ResolvedPronunciation>,
    all_have_plan: bool,
    all_have_phone_ranges: bool,
    natural_v2: bool,
) -> Option<Vec<MoraPlan>> {
    if !all_have_plan {
        return None;
    }
    let mut offset = 0;
    let mut nucleus_offset = 0;
    let mut syllable_offset = 0;
    let mut result = Vec::new();
    for part in parts {
        let mut part_plan = part.plan.unwrap_or_default();
        let local_nucleus_max = part_plan.iter().filter_map(|mora| mora.nucleus_id).max();
        let local_syllable_max = part_plan.iter().map(|mora| mora.syllable_id).max();
        let local_end = part_plan
            .iter()
            .filter_map(|mora| mora.phone_range.as_ref().map(|range| range.end))
            .max()
            .unwrap_or(0);
        for mora in &mut part_plan {
            if natural_v2 {
                if let Some(nucleus_id) = &mut mora.nucleus_id {
                    *nucleus_id += nucleus_offset;
                }
                mora.syllable_id += syllable_offset;
            }
            if all_have_phone_ranges {
                if let Some(range) = &mut mora.phone_range {
                    range.start += offset;
                    range.end += offset;
                }
            } else {
                mora.phone_range = None;
            }
        }
        offset += local_end;
        if natural_v2 {
            nucleus_offset += local_nucleus_max.map_or(0, |id| id + 1);
            syllable_offset += local_syllable_max.map_or(0, |id| id + 1);
        }
        result.extend(part_plan);
    }
    Some(result)
}

fn split_known_compound<'a>(
    word: &'a str,
    user_dictionary: &HashMap<String, EnglishOverride>,
    natural_v2: bool,
) -> Option<Vec<&'a str>> {
    if word.len() < 6 || !word.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return None;
    }
    let mut best: Vec<Option<Vec<Range<usize>>>> = vec![None; word.len() + 1];
    best[0] = Some(Vec::new());
    for end in 3..=word.len() {
        for start in 0..=end - 3 {
            let Some(prefix) = best[start].as_ref() else {
                continue;
            };
            if prefix.len() >= 4 {
                continue;
            }
            let part = &word[start..end];
            if !user_dictionary.contains_key(part)
                && !cmu_lexicon().contains_key(part)
                && (natural_v2 || technical_override(part).is_none())
            {
                continue;
            }
            let mut candidate = prefix.clone();
            candidate.push(start..end);
            if best[end]
                .as_ref()
                .is_none_or(|existing| compound_path_better(&candidate, existing))
            {
                best[end] = Some(candidate);
            }
        }
    }
    let ranges = best.pop()??;
    (ranges.len() > 1).then(|| ranges.iter().map(|range| &word[range.clone()]).collect())
}

fn compound_path_better(candidate: &[Range<usize>], existing: &[Range<usize>]) -> bool {
    candidate.len() < existing.len()
        || (candidate.len() == existing.len()
            && candidate
                .iter()
                .map(Range::len)
                .cmp(existing.iter().map(Range::len))
                .is_gt())
}

fn resolve_inflection(
    word: &str,
    natural_v2: bool,
    v3_profile: Option<PronunciationProfile>,
) -> Option<ResolvedPronunciation> {
    let lexicon = cmu_lexicon();
    let mut stems = Vec::new();
    if let Some(stem) = word.strip_suffix("'s") {
        stems.push((stem.to_owned(), Inflection::Possessive));
    }
    if let Some(stem) = word.strip_suffix("ies") {
        stems.push((format!("{stem}y"), Inflection::PluralS));
    }
    if let Some(stem) = word.strip_suffix("ed") {
        stems.push((stem.to_owned(), Inflection::Past));
    }
    if word.ends_with("ed")
        && let Some(stem) = word.strip_suffix('d')
        && !stem.is_empty()
    {
        stems.push((stem.to_owned(), Inflection::Past));
    }
    if let Some(stem) = word.strip_suffix("es") {
        stems.push((stem.to_owned(), Inflection::PluralEs));
    }
    if let Some(stem) = word.strip_suffix('s') {
        stems.push((stem.to_owned(), Inflection::PluralS));
    }

    for (stem, kind) in stems {
        let Some(base) = lexicon.get(&stem) else {
            continue;
        };
        for (variant_index, base_phones) in base.iter().enumerate() {
            if map_arpabet_version(base_phones, natural_v2, v3_profile, &stem).is_none() {
                continue;
            }
            let Some(last_phone) = base_phones.last() else {
                continue;
            };
            let final_sibilant =
                matches!(last_phone.as_str(), "S" | "Z" | "SH" | "ZH" | "CH" | "JH");
            if matches!(kind, Inflection::PluralEs) && !final_sibilant {
                continue;
            }
            let suffix_phones: &[&str] = match kind {
                Inflection::Past if matches!(last_phone.as_str(), "T" | "D") => &["IH0", "D"],
                Inflection::Past
                    if matches!(
                        last_phone.as_str(),
                        "P" | "K" | "F" | "TH" | "S" | "SH" | "CH"
                    ) =>
                {
                    &["T"]
                }
                Inflection::Past => &["D"],
                Inflection::Possessive | Inflection::PluralS | Inflection::PluralEs
                    if final_sibilant =>
                {
                    &["IH0", "Z"]
                }
                Inflection::Possessive | Inflection::PluralS | Inflection::PluralEs
                    if matches!(last_phone.as_str(), "P" | "T" | "K" | "F" | "TH") =>
                {
                    &["S"]
                }
                Inflection::Possessive | Inflection::PluralS | Inflection::PluralEs => &["Z"],
            };
            let mut phones = base_phones.clone();
            phones.extend(suffix_phones.iter().map(|phone| (*phone).to_owned()));
            if let Some(plan) = map_arpabet_version(&phones, natural_v2, v3_profile, word) {
                return Some(from_plan(
                    plan,
                    PronunciationSource::Derived,
                    variant_index,
                    base.len() > 1,
                ));
            }
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Inflection {
    Possessive,
    PluralEs,
    PluralS,
    Past,
}

fn resolve_cmu(
    key: &str,
    preferred_variant: Option<usize>,
    natural_v2: bool,
    v3_profile: Option<PronunciationProfile>,
) -> Option<ResolvedPronunciation> {
    let candidates = cmu_lexicon().get(key)?;
    let requested_variant = preferred_variant.filter(|index| *index < candidates.len());
    let ambiguous = candidates.len() > 1 && requested_variant.is_none();
    let order = requested_variant
        .into_iter()
        .chain(0..candidates.len())
        .collect::<Vec<_>>();
    order.into_iter().find_map(|variant_index| {
        let phones = &candidates[variant_index];
        map_arpabet_version(phones, natural_v2, v3_profile, key).map(|plan| ResolvedPronunciation {
            kana: plan.iter().map(|mora| mora.text.as_str()).collect(),
            plan: Some(plan),
            source: PronunciationSource::CmuDictionary,
            variant_index,
            ambiguous,
        })
    })
}

fn resolve_oov_or_spelling(
    word: &str,
    key: &str,
    g2p: &G2p,
    natural_v2: bool,
    v3_profile: Option<PronunciationProfile>,
) -> ResolvedPronunciation {
    let phones = g2p.oov_arpabet(key);
    let max_phones = (8 * word.chars().count() + 16).min(512);
    (phones.len() <= max_phones)
        .then(|| map_arpabet_version(&phones, natural_v2, v3_profile, word))
        .flatten()
        .map(|plan| from_plan(plan, PronunciationSource::OovModel, 0, false))
        .unwrap_or_else(|| spelling_fallback(word))
}

fn map_arpabet_version(
    symbols: &[String],
    natural_v2: bool,
    v3_profile: Option<PronunciationProfile>,
    spelling: &str,
) -> Option<Vec<MoraPlan>> {
    if let Some(profile) = v3_profile {
        crate::transducer::map_arpabet_v3(symbols, spelling, profile)
    } else if natural_v2 {
        crate::transducer::map_arpabet_v2(symbols)
    } else {
        map_arpabet(symbols)
    }
}

fn from_plan(
    plan: Vec<MoraPlan>,
    source: PronunciationSource,
    variant_index: usize,
    ambiguous: bool,
) -> ResolvedPronunciation {
    let kana = plan.iter().map(|mora| mora.text.as_str()).collect();
    ResolvedPronunciation {
        kana,
        plan: Some(plan),
        source,
        variant_index,
        ambiguous,
    }
}

fn technical_override(key: &str) -> Option<&'static str> {
    match key {
        "voicevox" => Some("ボイスボックス"),
        "audioquery" => Some("オーディオクエリ"),
        "http" => Some("エイチティーティーピー"),
        "cuda" => Some("クーダ"),
        "ipv6" => Some("アイピーブイシックス"),
        "serde" => Some("サード"),
        "tokio" => Some("トキオ"),
        "kurosabi" => Some("クロサビ"),
        _ => None,
    }
}

fn split_identifier(word: &str) -> Option<Vec<&str>> {
    let mut boundaries = vec![0];
    let chars = word.char_indices().collect::<Vec<_>>();
    for index in 0..chars.len() {
        let (byte, current) = chars[index];
        if matches!(current, '_' | '-') {
            boundaries.push(byte);
            boundaries.push(byte + current.len_utf8());
            continue;
        }
        let Some(&(next_byte, next)) = chars.get(index + 1) else {
            continue;
        };
        if matches!(next, '_' | '-') {
            continue;
        }
        let split = (current.is_ascii_lowercase() && next.is_ascii_uppercase())
            || (current.is_ascii_uppercase()
                && next.is_ascii_uppercase()
                && chars
                    .get(index + 2)
                    .is_some_and(|(_, after)| after.is_ascii_lowercase()))
            || (current.is_ascii_alphabetic() && next.is_ascii_digit())
            || (current.is_ascii_digit() && next.is_ascii_alphabetic());
        if split {
            boundaries.push(next_byte);
        }
    }
    boundaries.push(word.len());
    boundaries.sort_unstable();
    boundaries.dedup();
    let parts = boundaries
        .windows(2)
        .filter_map(|range| word.get(range[0]..range[1]))
        .filter(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric())
        })
        .collect::<Vec<_>>();
    (parts.len() > 1).then_some(parts)
}

fn spell_digits(digits: &str) -> ResolvedPronunciation {
    const DIGITS: [&str; 10] = [
        "ゼロ",
        "イチ",
        "ニ",
        "サン",
        "ヨン",
        "ゴ",
        "ロク",
        "ナナ",
        "ハチ",
        "キュウ",
    ];
    ResolvedPronunciation {
        kana: digits
            .chars()
            .filter_map(|digit| digit.to_digit(10).map(|digit| DIGITS[digit as usize]))
            .collect(),
        plan: None,
        source: PronunciationSource::SpellingFallback,
        variant_index: 0,
        ambiguous: false,
    }
}

fn spelling_fallback(word: &str) -> ResolvedPronunciation {
    const LETTERS: [&str; 26] = [
        "エー",
        "ビー",
        "シー",
        "ディー",
        "イー",
        "エフ",
        "ジー",
        "エイチ",
        "アイ",
        "ジェー",
        "ケー",
        "エル",
        "エム",
        "エヌ",
        "オー",
        "ピー",
        "キュー",
        "アール",
        "エス",
        "ティー",
        "ユー",
        "ブイ",
        "ダブリュー",
        "エックス",
        "ワイ",
        "ゼット",
    ];
    let kana = word
        .chars()
        .filter_map(|character| {
            if character.is_ascii_alphabetic() {
                Some(LETTERS[character.to_ascii_lowercase() as usize - b'a' as usize])
            } else if character.is_ascii_digit() {
                let digit = character.to_digit(10)? as usize;
                Some(
                    [
                        "ゼロ",
                        "イチ",
                        "ニ",
                        "サン",
                        "ヨン",
                        "ゴ",
                        "ロク",
                        "ナナ",
                        "ハチ",
                        "キュウ",
                    ][digit],
                )
            } else {
                None
            }
        })
        .collect::<String>();
    ResolvedPronunciation {
        kana,
        plan: None,
        source: PronunciationSource::SpellingFallback,
        variant_index: 0,
        ambiguous: false,
    }
}

fn map_arpabet(symbols: &[String]) -> Option<Vec<MoraPlan>> {
    if symbols.is_empty() || symbols.len() > 512 {
        return None;
    }
    let phones = symbols
        .iter()
        .enumerate()
        .map(|(index, symbol)| {
            parse_phone(symbol).map(|mut phone| {
                phone.index = index;
                phone
            })
        })
        .collect::<Option<Vec<_>>>()?;
    if phones.is_empty() || !phones.iter().any(|phone| is_vowel(&phone.symbol)) {
        return None;
    }
    let mut result = Vec::new();
    let mut onset = Vec::<Phone>::new();
    let mut next_nucleus = 0;
    let mut last_nucleus: Option<(usize, String, Stress)> = None;

    for (index, phone) in phones.iter().enumerate() {
        if !is_vowel(&phone.symbol) {
            onset.push(phone.clone());
            continue;
        }
        let nucleus_id = next_nucleus;
        next_nucleus += 1;
        let (first_vowel, tail, tail_role) = vowel_sequence(&phone.symbol, phone.stress);
        let mut consonant = None;
        let mut consonant_phone_range = None;
        if let Some(last) = onset.pop() {
            let fusion_phone = onset.last().map(|previous| previous.index);
            let fused = merge_onset(&mut onset, &last, first_vowel);
            for cluster_phone in onset.drain(..) {
                if cluster_phone.symbol == "NG" {
                    emit_special_nasal(
                        &mut result,
                        Some(nucleus_id),
                        cluster_phone.index..cluster_phone.index + 1,
                    );
                } else if cluster_phone.symbol == "M"
                    && matches!(last.symbol.as_str(), "B" | "P" | "M")
                {
                    emit_special_nasal(
                        &mut result,
                        Some(nucleus_id),
                        cluster_phone.index..cluster_phone.index + 1,
                    );
                } else {
                    emit_standalone(
                        &mut result,
                        &cluster_phone.symbol,
                        MoraRole::InsertedCluster,
                        cluster_phone.stress,
                        Some(nucleus_id),
                        cluster_phone.index..cluster_phone.index + 1,
                    );
                }
            }
            if let Some(merged) = fused {
                consonant = Some(merged);
                consonant_phone_range = Some(fusion_phone.unwrap_or(last.index)..last.index + 1);
            } else if last.symbol == "NG" {
                emit_special_nasal(&mut result, Some(nucleus_id), last.index..last.index + 1);
                consonant = Some("g");
                consonant_phone_range = Some(last.index..last.index + 1);
            } else {
                consonant = Some(consonant_key(&last.symbol)?);
                consonant_phone_range = Some(last.index..last.index + 1);
            }
        }
        let nucleus = if let Some(consonant) = consonant {
            cv_kana(consonant, first_vowel)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let standalone = standalone_kana(consonant).unwrap_or("ウ").to_owned();
                    result.push(mora_plan(
                        &standalone,
                        MoraRole::InsertedCluster,
                        phone.stress,
                        Some(nucleus_id),
                        consonant_phone_range.clone(),
                    ));
                    vowel_kana(first_vowel).to_owned()
                })
        } else {
            vowel_kana(first_vowel).to_owned()
        };
        let nucleus_phone_start = consonant_phone_range
            .as_ref()
            .map_or(index, |range| range.start);
        result.push(mora_plan(
            &nucleus,
            MoraRole::Nucleus,
            phone.stress,
            Some(nucleus_id),
            Some(nucleus_phone_start..index + 1),
        ));
        if let Some(tail) = tail {
            result.push(mora_plan(
                vowel_kana(tail),
                tail_role,
                Stress::Unknown,
                Some(nucleus_id),
                Some(index..index + 1),
            ));
        }
        last_nucleus = Some((index, phone.symbol.clone(), phone.stress));
    }

    let final_cluster = !onset.is_empty();
    if final_cluster {
        if onset.len() == 1
            && let (Some((vowel_index, vowel, stress)), Some(stop)) = (last_nucleus, onset.first())
            && vowel_index + 2 == phones.len()
            && matches!(vowel.as_str(), "AE" | "EH" | "IH" | "AH" | "UH" | "AA")
            && matches!(stress, Stress::Primary | Stress::Secondary)
            && matches!(stop.symbol.as_str(), "P" | "T" | "K" | "CH")
        {
            result.push(mora_plan(
                "ッ",
                MoraRole::SpecialClosure,
                Stress::Unknown,
                None,
                Some(stop.index..stop.index + 1),
            ));
        }
        let final_index = onset.len() - 1;
        for (index, phone) in onset.drain(..).enumerate() {
            let role = if index == final_index {
                MoraRole::InsertedFinal
            } else {
                MoraRole::InsertedCluster
            };
            emit_standalone(
                &mut result,
                &phone.symbol,
                role,
                phone.stress,
                None,
                phone.index..phone.index + 1,
            );
        }
    }
    (!result.is_empty()).then_some(result)
}

pub(super) fn parse_phone(symbol: &str) -> Option<Phone> {
    let (symbol, stress) =
        if symbol.len() > 1 && symbol.as_bytes().last().is_some_and(u8::is_ascii_digit) {
            let (&stress, symbol) = symbol.as_bytes().split_last()?;
            let stress = match stress {
                b'0' => Stress::Unstressed,
                b'1' => Stress::Primary,
                b'2' => Stress::Secondary,
                _ => return None,
            };
            (std::str::from_utf8(symbol).ok()?, stress)
        } else {
            (symbol, Stress::Unknown)
        };
    let symbol = symbol.to_ascii_uppercase();
    let known = matches!(
        symbol.as_str(),
        "AA" | "AE"
            | "AH"
            | "AO"
            | "AW"
            | "AY"
            | "EH"
            | "ER"
            | "EY"
            | "IH"
            | "IY"
            | "OW"
            | "OY"
            | "UH"
            | "UW"
            | "B"
            | "CH"
            | "D"
            | "DH"
            | "F"
            | "G"
            | "HH"
            | "JH"
            | "K"
            | "L"
            | "M"
            | "N"
            | "NG"
            | "P"
            | "R"
            | "S"
            | "SH"
            | "T"
            | "TH"
            | "V"
            | "W"
            | "Y"
            | "Z"
            | "ZH"
    );
    known.then_some(Phone {
        symbol,
        stress,
        index: 0,
    })
}

pub(super) fn is_vowel(phone: &str) -> bool {
    matches!(
        phone,
        "AA" | "AE"
            | "AH"
            | "AO"
            | "AW"
            | "AY"
            | "EH"
            | "ER"
            | "EY"
            | "IH"
            | "IY"
            | "OW"
            | "OY"
            | "UH"
            | "UW"
    )
}

fn vowel_sequence(phone: &str, stress: Stress) -> (&'static str, Option<&'static str>, MoraRole) {
    match phone {
        "AA" | "AE" | "AH" | "ER" => (
            "a",
            (phone == "ER" && stress != Stress::Unstressed).then_some("a"),
            MoraRole::LengthTail,
        ),
        "AO" => ("o", None, MoraRole::LengthTail),
        "AW" => ("a", Some("u"), MoraRole::GlideTail),
        "AY" => ("a", Some("i"), MoraRole::GlideTail),
        "EH" => ("e", None, MoraRole::LengthTail),
        "EY" => ("e", Some("i"), MoraRole::GlideTail),
        "IH" => ("i", None, MoraRole::LengthTail),
        "IY" if stress != Stress::Unstressed => ("i", Some("i"), MoraRole::LengthTail),
        "IY" => ("i", None, MoraRole::LengthTail),
        "OW" => ("o", Some("u"), MoraRole::GlideTail),
        "OY" => ("o", Some("i"), MoraRole::GlideTail),
        "UH" => ("u", None, MoraRole::LengthTail),
        "UW" if stress != Stress::Unstressed => ("u", Some("u"), MoraRole::LengthTail),
        "UW" => ("u", None, MoraRole::LengthTail),
        _ => ("a", None, MoraRole::LengthTail),
    }
}

fn consonant_key(phone: &str) -> Option<&'static str> {
    Some(match phone {
        "B" => "b",
        "CH" => "ch",
        "D" => "d",
        "DH" => "z",
        "F" => "f",
        "G" => "g",
        "HH" => "h",
        "JH" | "ZH" => "j",
        "K" => "k",
        "L" | "R" => "r",
        "M" => "m",
        "N" => "n",
        "P" => "p",
        "S" | "TH" => "s",
        "SH" => "sh",
        "T" => "t",
        "V" => "v",
        "W" => "w",
        "Y" => "y",
        "Z" => "z",
        "NG" => "g",
        _ => return None,
    })
}

fn merge_onset(onset: &mut Vec<Phone>, last: &Phone, vowel: &str) -> Option<&'static str> {
    let previous = onset.last()?;
    let merged = match (previous.symbol.as_str(), last.symbol.as_str()) {
        ("K", "W") => "kw",
        ("G", "W") => "gw",
        ("K", "Y") => "ky",
        ("G", "Y") => "gy",
        ("P", "Y") => "py",
        ("B", "Y") => "by",
        ("M", "Y") => "my",
        ("N", "Y") => "ny",
        ("R" | "L", "Y") => "ry",
        ("H", "Y") => "hy",
        ("T", "Y") => "ty",
        ("D", "Y") => "dy",
        ("T", "S") => "ts",
        _ => return None,
    };
    if cv_kana(merged, vowel).is_some() {
        onset.pop();
        Some(merged)
    } else {
        None
    }
}

fn mora_plan(
    text: &str,
    role: MoraRole,
    stress: Stress,
    nucleus_id: Option<usize>,
    phone_range: Option<Range<usize>>,
) -> MoraPlan {
    let (consonant, vowel) = core_phoneme_for_kana(text)
        .map(|(consonant, vowel)| (consonant, Some(vowel)))
        .unwrap_or((None, None));
    MoraPlan {
        text: text.to_owned(),
        consonant,
        vowel,
        role,
        stress,
        nucleus_id,
        syllable_id: nucleus_id.unwrap_or_default(),
        nucleus_phone: None,
        rule_id: "legacy_arpabet_rule".to_owned(),
        phone_range,
    }
}

pub(super) fn legal_core_mora(text: &str) -> Option<(Option<&'static str>, &'static str)> {
    static INVENTORY: OnceLock<Vec<Value>> = OnceLock::new();
    let inventory = INVENTORY.get_or_init(|| {
        serde_json::from_str(include_str!("../data/mora_inventory.json"))
            .expect("fixed CORE mora inventory must be valid")
    });
    let mora = inventory
        .iter()
        .find(|mora| mora.get("text").and_then(Value::as_str) == Some(text))?;
    let consonant = mora.get("consonant").and_then(Value::as_str);
    let vowel = mora.get("vowel").and_then(Value::as_str)?;
    Some((consonant, vowel))
}

pub(super) fn legal_core_mora_v3(text: &str) -> Option<(Option<&'static str>, &'static str)> {
    if let Some(mapping) = legal_core_mora(text) {
        return Some(mapping);
    }
    static EXTENSIONS: OnceLock<Vec<Value>> = OnceLock::new();
    let extensions = EXTENSIONS.get_or_init(|| {
        serde_json::from_str(include_str!("../data/phonetic_v3_mora_extensions.json"))
            .expect("NaturalV3 official mora extensions must be valid JSON")
    });
    let mora = extensions
        .iter()
        .find(|mora| mora.get("text").and_then(Value::as_str) == Some(text))?;
    let consonant = mora.get("consonant").and_then(Value::as_str);
    let vowel = mora.get("vowel").and_then(Value::as_str)?;
    Some((consonant, vowel))
}

pub(super) fn legal_core_cv(consonant: &str, vowel: &str) -> Option<&'static str> {
    static INVENTORY: OnceLock<Vec<Value>> = OnceLock::new();
    let inventory = INVENTORY.get_or_init(|| {
        serde_json::from_str(include_str!("../data/mora_inventory.json"))
            .expect("fixed CORE mora inventory must be valid")
    });
    inventory.iter().find_map(|mora| {
        let mapped_consonant = mora
            .get("consonant")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mapped_vowel = mora
            .get("vowel")
            .and_then(Value::as_str)
            .unwrap_or_default();
        (mapped_consonant == consonant && mapped_vowel == vowel)
            .then(|| mora.get("text").and_then(Value::as_str))
            .flatten()
    })
}

pub(super) fn legal_core_cv_v3(consonant: &str, vowel: &str) -> Option<&'static str> {
    legal_core_cv(consonant, vowel).or_else(|| {
        static EXTENSIONS: OnceLock<Vec<Value>> = OnceLock::new();
        let extensions = EXTENSIONS.get_or_init(|| {
            serde_json::from_str(include_str!("../data/phonetic_v3_mora_extensions.json"))
                .expect("NaturalV3 official mora extensions must be valid JSON")
        });
        extensions.iter().find_map(|mora| {
            let mapped_consonant = mora
                .get("consonant")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mapped_vowel = mora
                .get("vowel")
                .and_then(Value::as_str)
                .unwrap_or_default();
            (mapped_consonant == consonant && mapped_vowel == vowel)
                .then(|| mora.get("text").and_then(Value::as_str))
                .flatten()
        })
    })
}

fn core_phoneme_for_kana(text: &str) -> Option<(Option<&'static str>, &'static str)> {
    if text == "ン" {
        return Some((None, "N"));
    }
    if text == "ッ" {
        return Some((None, "cl"));
    }
    for vowel in ["a", "i", "u", "e", "o"] {
        if vowel_kana(vowel) == text {
            return Some((None, vowel));
        }
    }
    for consonant in [
        "b", "p", "k", "g", "s", "z", "t", "d", "sh", "ch", "j", "f", "h", "v", "m", "n", "r", "w",
        "y", "ts", "kw", "gw", "ky", "gy", "py", "by", "my", "ny", "ry", "hy", "ty", "dy",
    ] {
        for vowel in ["a", "i", "u", "e", "o"] {
            if cv_kana(consonant, vowel) == Some(text) {
                return Some((Some(consonant), vowel));
            }
        }
    }
    None
}

fn emit_special_nasal(
    result: &mut Vec<MoraPlan>,
    nucleus_id: Option<usize>,
    phone_range: Range<usize>,
) {
    result.push(mora_plan(
        "ン",
        MoraRole::SpecialNasal,
        Stress::Unknown,
        nucleus_id,
        Some(phone_range),
    ));
}

fn emit_standalone(
    result: &mut Vec<MoraPlan>,
    phone: &str,
    role: MoraRole,
    stress: Stress,
    nucleus_id: Option<usize>,
    phone_range: Range<usize>,
) {
    if matches!(phone, "N" | "NG") {
        emit_special_nasal(result, nucleus_id, phone_range);
        return;
    }
    let text = match phone {
        "M" => "ム",
        other => consonant_key(other)
            .and_then(standalone_kana)
            .unwrap_or("ウ"),
    };
    result.push(mora_plan(text, role, stress, nucleus_id, Some(phone_range)));
}

fn vowel_kana(vowel: &str) -> &'static str {
    match vowel {
        "a" => "ア",
        "i" => "イ",
        "u" => "ウ",
        "e" => "エ",
        "o" => "オ",
        _ => "ア",
    }
}

pub(super) fn standalone_kana(consonant: &str) -> Option<&'static str> {
    Some(match consonant {
        "b" => "ブ",
        "ch" => "チ",
        "d" => "ド",
        "f" | "h" => "フ",
        "g" => "グ",
        "j" => "ジ",
        "k" => "ク",
        "m" => "ム",
        "n" => "ン",
        "p" => "プ",
        "r" => "ル",
        "s" => "ス",
        "sh" => "シュ",
        "t" => "ト",
        "v" => "ヴ",
        "w" => "ウ",
        "y" => "イ",
        "z" => "ズ",
        _ => return None,
    })
}

fn cv_kana(consonant: &str, vowel: &str) -> Option<&'static str> {
    Some(match (consonant, vowel) {
        ("b", "a") => "バ",
        ("b", "i") => "ビ",
        ("b", "u") => "ブ",
        ("b", "e") => "ベ",
        ("b", "o") => "ボ",
        ("p", "a") => "パ",
        ("p", "i") => "ピ",
        ("p", "u") => "プ",
        ("p", "e") => "ペ",
        ("p", "o") => "ポ",
        ("k", "a") => "カ",
        ("k", "i") => "キ",
        ("k", "u") => "ク",
        ("k", "e") => "ケ",
        ("k", "o") => "コ",
        ("g", "a") => "ガ",
        ("g", "i") => "ギ",
        ("g", "u") => "グ",
        ("g", "e") => "ゲ",
        ("g", "o") => "ゴ",
        ("s", "a") => "サ",
        ("s", "i") => "スィ",
        ("s", "u") => "ス",
        ("s", "e") => "セ",
        ("s", "o") => "ソ",
        ("z", "a") => "ザ",
        ("z", "i") => "ズィ",
        ("z", "u") => "ズ",
        ("z", "e") => "ゼ",
        ("z", "o") => "ゾ",
        ("t", "a") => "タ",
        ("t", "i") => "ティ",
        ("t", "u") => "トゥ",
        ("t", "e") => "テ",
        ("t", "o") => "ト",
        ("d", "a") => "ダ",
        ("d", "i") => "ディ",
        ("d", "u") => "ドゥ",
        ("d", "e") => "デ",
        ("d", "o") => "ド",
        ("sh", "a") => "シャ",
        ("sh", "i") => "シ",
        ("sh", "u") => "シュ",
        ("sh", "e") => "シェ",
        ("sh", "o") => "ショ",
        ("ch", "a") => "チャ",
        ("ch", "i") => "チ",
        ("ch", "u") => "チュ",
        ("ch", "e") => "チェ",
        ("ch", "o") => "チョ",
        ("j", "a") => "ジャ",
        ("j", "i") => "ジ",
        ("j", "u") => "ジュ",
        ("j", "e") => "ジェ",
        ("j", "o") => "ジョ",
        ("h", "a") => "ハ",
        ("h", "i") => "ヒ",
        ("h", "u") => "フ",
        ("h", "e") => "ヘ",
        ("h", "o") => "ホ",
        ("f", "a") => "ファ",
        ("f", "i") => "フィ",
        ("f", "u") => "フ",
        ("f", "e") => "フェ",
        ("f", "o") => "フォ",
        ("v", "a") => "ヴァ",
        ("v", "i") => "ヴィ",
        ("v", "u") => "ヴ",
        ("v", "e") => "ヴェ",
        ("v", "o") => "ヴォ",
        ("m", "a") => "マ",
        ("m", "i") => "ミ",
        ("m", "u") => "ム",
        ("m", "e") => "メ",
        ("m", "o") => "モ",
        ("n", "a") => "ナ",
        ("n", "i") => "ニ",
        ("n", "u") => "ヌ",
        ("n", "e") => "ネ",
        ("n", "o") => "ノ",
        ("r", "a") => "ラ",
        ("r", "i") => "リ",
        ("r", "u") => "ル",
        ("r", "e") => "レ",
        ("r", "o") => "ロ",
        ("w", "a") => "ワ",
        ("w", "i") => "ウィ",
        ("w", "e") => "ウェ",
        ("w", "o") => "ウォ",
        ("y", "a") => "ヤ",
        ("y", "u") => "ユ",
        ("y", "e") => "イェ",
        ("y", "o") => "ヨ",
        ("ts", "a") => "ツァ",
        ("ts", "i") => "ツィ",
        ("ts", "u") => "ツ",
        ("ts", "e") => "ツェ",
        ("ts", "o") => "ツォ",
        ("kw", "a") => "クァ",
        ("kw", "i") => "クィ",
        ("kw", "e") => "クェ",
        ("kw", "o") => "クォ",
        ("gw", "a") => "グァ",
        ("gw", "i") => "グィ",
        ("gw", "e") => "グェ",
        ("gw", "o") => "グォ",
        ("ky", "a") => "キャ",
        ("ky", "u") => "キュ",
        ("ky", "e") => "キェ",
        ("ky", "o") => "キョ",
        ("gy", "a") => "ギャ",
        ("gy", "u") => "ギュ",
        ("gy", "e") => "ギェ",
        ("gy", "o") => "ギョ",
        ("py", "a") => "ピャ",
        ("py", "u") => "ピュ",
        ("py", "e") => "ピェ",
        ("py", "o") => "ピョ",
        ("by", "a") => "ビャ",
        ("by", "u") => "ビュ",
        ("by", "e") => "ビェ",
        ("by", "o") => "ビョ",
        ("my", "a") => "ミャ",
        ("my", "u") => "ミュ",
        ("my", "e") => "ミェ",
        ("my", "o") => "ミョ",
        ("ny", "a") => "ニャ",
        ("ny", "u") => "ニュ",
        ("ny", "e") => "ニェ",
        ("ny", "o") => "ニョ",
        ("ry", "a") => "リャ",
        ("ry", "u") => "リュ",
        ("ry", "e") => "リェ",
        ("ry", "o") => "リョ",
        ("hy", "a") => "ヒャ",
        ("hy", "u") => "ヒュ",
        ("hy", "e") => "ヒェ",
        ("hy", "o") => "ヒョ",
        ("ty", "a") => "テャ",
        ("ty", "u") => "テュ",
        ("ty", "e") => "テェ",
        ("ty", "o") => "テョ",
        ("dy", "a") => "デャ",
        ("dy", "u") => "デュ",
        ("dy", "e") => "デェ",
        ("dy", "o") => "デョ",
        _ => return None,
    })
}

pub fn haqumei_mapping_to_accent_phrases(
    mapping: Vec<WordPhonemeProsody>,
) -> anyhow::Result<Vec<AccentPhrase>> {
    Ok(adapt_haqumei_mapping(mapping, None)?.phrases)
}

pub struct HaqumeiAlignment {
    pub phrases: Vec<AccentPhrase>,
    pub mora_owners: Vec<Vec<Option<usize>>>,
}

pub fn haqumei_mapping_to_accent_phrases_with_owners(
    mapping: Vec<WordPhonemeProsody>,
    english_spans: &[Range<usize>],
    prepared_char_count: usize,
) -> anyhow::Result<HaqumeiAlignment> {
    adapt_haqumei_mapping(mapping, Some((english_spans, prepared_char_count)))
}

fn adapt_haqumei_mapping(
    mapping: Vec<WordPhonemeProsody>,
    ownership: Option<(&[Range<usize>], usize)>,
) -> anyhow::Result<HaqumeiAlignment> {
    let mut result = Vec::new();
    let mut mora_owners = Vec::new();
    let mut builder = HqAccentBuilder::default();
    let mut span_coverage = ownership.map(|(spans, _)| {
        spans
            .iter()
            .map(|span| vec![0_u8; span.len()])
            .collect::<Vec<_>>()
    });
    for word in mapping {
        let owner = ownership
            .map(|(spans, prepared_char_count)| {
                map_word_owner(&word.char_span, spans, prepared_char_count)
            })
            .transpose()?
            .flatten();
        if let (Some((spans, _)), Some(owner), Some(coverage)) =
            (ownership, owner, span_coverage.as_mut())
        {
            for character in word.char_span.clone() {
                let relative = character - spans[owner].start;
                coverage[owner][relative] = coverage[owner][relative].saturating_add(1);
            }
        }
        let labels = word
            .phonemes
            .iter()
            .map(|phoneme| match phoneme {
                ProsodicPhoneme::Phoneme { phoneme, pitch } => {
                    format!("{}:{pitch:?}", phoneme.as_str())
                }
                ProsodicPhoneme::AccentPhraseBoundary => "<accent-boundary>".to_owned(),
                ProsodicPhoneme::Pause => "<pause>".to_owned(),
                ProsodicPhoneme::Interrogative => "<interrogative>".to_owned(),
                ProsodicPhoneme::Exclamatory => "<exclamatory>".to_owned(),
            })
            .collect::<Vec<_>>();
        tracing::debug!(
            char_span = %format!("{}..{}", word.char_span.start, word.char_span.end),
            owner,
            accent_nucleus = word.accent_nucleus,
            labels = ?labels,
            "Haqumei word and phoneme labels"
        );
        let word_start = builder.moras.len();
        if word.accent_nucleus > 0 {
            builder.fallback_accent = Some(word_start + word.accent_nucleus as usize);
        }
        for phoneme in word.phonemes {
            match phoneme {
                ProsodicPhoneme::Phoneme { phoneme, pitch } => {
                    if phoneme.as_str() == "pau" {
                        if let Some((phrase, owners)) = builder.finish(true, false)? {
                            result.push(phrase);
                            mora_owners.push(owners);
                        } else if let Some(phrase) = result.last_mut() {
                            phrase.pause_mora = Some(pause_mora());
                        }
                    } else {
                        builder.push_phone(phoneme.as_str(), pitch, owner)?;
                    }
                }
                ProsodicPhoneme::AccentPhraseBoundary => {
                    if let Some((phrase, owners)) = builder.finish(false, false)? {
                        result.push(phrase);
                        mora_owners.push(owners);
                    }
                }
                ProsodicPhoneme::Pause => {
                    if let Some((phrase, owners)) = builder.finish(true, false)? {
                        result.push(phrase);
                        mora_owners.push(owners);
                    } else if let Some(phrase) = result.last_mut() {
                        phrase.pause_mora = Some(pause_mora());
                    }
                }
                ProsodicPhoneme::Interrogative => {
                    if let Some((phrase, owners)) = builder.finish(false, true)? {
                        result.push(phrase);
                        mora_owners.push(owners);
                    } else if let Some(phrase) = result.last_mut() {
                        phrase.is_interrogative = true;
                    }
                }
                ProsodicPhoneme::Exclamatory => {
                    if let Some((phrase, owners)) = builder.finish(false, false)? {
                        result.push(phrase);
                        mora_owners.push(owners);
                    }
                }
            }
        }
    }
    if let Some((phrase, owners)) = builder.finish(false, false)? {
        result.push(phrase);
        mora_owners.push(owners);
    }

    if let (Some((spans, _)), Some(coverage)) = (ownership, span_coverage) {
        for (span, coverage) in spans.iter().zip(coverage) {
            anyhow::ensure!(
                coverage.iter().all(|count| *count == 1),
                "Haqumei character mapping did not cover an English span exactly once"
            );
            anyhow::ensure!(!span.is_empty(), "prepared English span is empty");
        }
    }
    tracing::debug!(
        phrase_moras = ?result.iter().map(|phrase| phrase.moras.iter().map(|mora| mora.text.as_str()).collect::<String>()).collect::<Vec<_>>(),
        phrase_accents = ?result.iter().map(|phrase| phrase.accent.get()).collect::<Vec<_>>(),
        "Haqumei accent phrase assembly"
    );
    Ok(HaqumeiAlignment {
        phrases: result,
        mora_owners,
    })
}

fn map_word_owner(
    word_span: &Range<usize>,
    english_spans: &[Range<usize>],
    prepared_char_count: usize,
) -> anyhow::Result<Option<usize>> {
    anyhow::ensure!(
        word_span.start <= word_span.end && word_span.end <= prepared_char_count,
        "Haqumei character span is outside the prepared text"
    );
    let overlapping = english_spans
        .iter()
        .enumerate()
        .filter(|(_, span)| span.start < word_span.end && word_span.start < span.end)
        .map(|(index, span)| (index, span))
        .collect::<Vec<_>>();
    match overlapping.as_slice() {
        [] => Ok(None),
        [(index, span)] if span.start <= word_span.start && word_span.end <= span.end => {
            Ok(Some(*index))
        }
        _ => anyhow::bail!("Haqumei word mapping crosses an English or language boundary"),
    }
}

#[derive(Default)]
struct HqAccentBuilder {
    moras: Vec<Value>,
    owners: Vec<Option<usize>>,
    pitches: Vec<Option<PitchAccent>>,
    pending_consonant: String,
    fallback_accent: Option<usize>,
}

impl HqAccentBuilder {
    fn push_phone(
        &mut self,
        phone: &str,
        pitch: Option<PitchAccent>,
        owner: Option<usize>,
    ) -> anyhow::Result<()> {
        if phone == "sp" {
            return Ok(());
        }
        if phone == "unk" {
            anyhow::bail!("Haqumei returned an unknown phoneme");
        }
        if matches!(phone, "N" | "Nm" | "Ng" | "Nd" | "Nq" | "Nr" | "Npl") {
            anyhow::ensure!(
                self.pending_consonant.is_empty(),
                "nasal followed an unpaired consonant"
            );
            self.push_special("N", "ン", pitch, owner);
            return Ok(());
        }
        if phone.starts_with("cl") {
            anyhow::ensure!(
                self.pending_consonant.is_empty(),
                "closure followed an unpaired consonant"
            );
            self.push_special("cl", "ッ", pitch, owner);
            return Ok(());
        }
        if matches!(
            phone,
            "a" | "e" | "i" | "o" | "u" | "A" | "E" | "I" | "O" | "U"
        ) {
            let vowel = phone.to_ascii_lowercase();
            let consonant =
                (!self.pending_consonant.is_empty()).then(|| self.pending_consonant.clone());
            let text = match consonant.as_deref() {
                Some(consonant) => haqumei_cv_kana(consonant, &vowel).with_context(|| {
                    format!("Haqumei emitted an unsupported mora {consonant}+{vowel}")
                })?,
                None => vowel_kana(&vowel),
            };
            self.moras
                .push(mora_value(text, consonant.as_deref(), phone));
            self.owners.push(owner);
            self.pitches.push(pitch);
            self.pending_consonant.clear();
            return Ok(());
        }
        anyhow::ensure!(
            self.pending_consonant.is_empty(),
            "Haqumei emitted a consonant cluster outside the VOICEVOX mora inventory"
        );
        self.pending_consonant.push_str(phone);
        Ok(())
    }

    fn push_special(
        &mut self,
        vowel: &str,
        text: &str,
        pitch: Option<PitchAccent>,
        owner: Option<usize>,
    ) {
        self.moras.push(mora_value(text, None, vowel));
        self.owners.push(owner);
        self.pitches.push(pitch);
    }

    fn finish(
        &mut self,
        with_pause: bool,
        is_interrogative: bool,
    ) -> anyhow::Result<Option<(AccentPhrase, Vec<Option<usize>>)>> {
        if self.moras.is_empty() {
            self.pending_consonant.clear();
            self.fallback_accent = None;
            return Ok(None);
        }
        anyhow::ensure!(
            self.pending_consonant.is_empty(),
            "Haqumei returned a trailing consonant without a mora"
        );
        let count = self.moras.len();
        let accent = self
            .pitches
            .windows(2)
            .position(|pair| pair == [Some(PitchAccent::High), Some(PitchAccent::Low)])
            .map(|fall| fall + 1)
            .or_else(|| self.fallback_accent.filter(|accent| *accent <= count))
            .unwrap_or(count)
            .clamp(1, count);
        let pause_mora = with_pause.then(pause_mora);
        let value = json!({
            "moras": std::mem::take(&mut self.moras),
            "accent": accent,
            "pause_mora": pause_mora,
            "is_interrogative": is_interrogative,
        });
        let owners = std::mem::take(&mut self.owners);
        self.pitches.clear();
        self.pending_consonant.clear();
        self.fallback_accent = None;
        serde_json::from_value(value)
            .map(|phrase| Some((phrase, owners)))
            .context("failed to adapt Haqumei prosody to AccentPhrase")
    }
}

fn pause_mora() -> voicevox_core::Mora {
    pause_mora_with_length(0.1)
}

pub(super) fn pause_mora_with_length(length: f32) -> voicevox_core::Mora {
    let mut value = mora_value("、", None, "pau");
    value["vowel_length"] = json!(length);
    serde_json::from_value(value).expect("the built-in pause mora is valid")
}

fn mora_value(text: &str, consonant: Option<&str>, vowel: &str) -> Value {
    json!({
        "text": text,
        "consonant": consonant,
        "consonant_length": consonant.map(|_| 0.1_f32),
        "vowel": vowel,
        "vowel_length": 0.1_f32,
        "pitch": 0.0,
    })
}

fn haqumei_cv_kana(consonant: &str, vowel: &str) -> Option<&'static str> {
    match (consonant, vowel) {
        ("kw", "a") => Some("クヮ"),
        ("gw", "a") => Some("グヮ"),
        _ => cv_kana(consonant, vowel),
    }
}

#[cfg(test)]
mod natural_v3_selection_tests {
    use super::*;

    #[test]
    fn natural_v3_mode_and_pronunciation_profiles_round_trip() {
        assert_eq!(
            EnglishMode::parse("natural_v3"),
            Some(EnglishMode::NaturalV3)
        );
        assert_eq!(EnglishMode::NaturalV3.as_str(), "natural_v3");
        assert_eq!(
            PronunciationProfile::parse("natural"),
            Some(PronunciationProfile::Natural)
        );
        assert_eq!(
            PronunciationProfile::parse("phonetic"),
            Some(PronunciationProfile::Phonetic)
        );
        assert_eq!(PronunciationProfile::Natural.as_str(), "natural");
        assert_eq!(PronunciationProfile::Phonetic.as_str(), "phonetic");
        assert_eq!(
            EnglishMode::parse("natural_v4"),
            Some(EnglishMode::NaturalV4)
        );
        assert_eq!(EnglishMode::NaturalV4.as_str(), "natural_v4");
        assert_eq!(
            EnglishMode::parse("natural_v5"),
            Some(EnglishMode::NaturalV5)
        );
        assert_eq!(EnglishMode::NaturalV5.as_str(), "natural_v5");
    }

    #[test]
    fn natural_v3_extends_only_its_legal_mora_inventory() {
        assert!(legal_core_mora("クェ").is_none());
        assert_eq!(legal_core_mora_v3("クェ"), Some((Some("kw"), "e")));
        assert_eq!(legal_core_cv_v3("kw", "e"), Some("クェ"));
        assert!(legal_core_cv("kw", "e").is_none());

        let extensions: Vec<Value> =
            serde_json::from_str(include_str!("../data/phonetic_v3_mora_extensions.json")).unwrap();
        let mut seen = std::collections::HashSet::new();
        for extension in extensions {
            let text = extension["text"].as_str().unwrap();
            let consonant = extension["consonant"].as_str().unwrap_or_default();
            let vowel = extension["vowel"].as_str().unwrap();
            assert!(seen.insert(text.to_owned()));
            assert_eq!(
                legal_core_mora_v3(text),
                Some(((!consonant.is_empty()).then_some(consonant), vowel))
            );
            let canonical = legal_core_cv_v3(consonant, vowel).unwrap();
            assert_eq!(
                legal_core_mora_v3(canonical),
                Some(((!consonant.is_empty()).then_some(consonant), vowel))
            );
        }
    }

    #[test]
    fn natural_v3_resolves_known_and_compound_words_through_phone_mapping() {
        let dictionary = HashMap::new();
        let engine = resolve_word_v3("engine", &dictionary, None, PronunciationProfile::Natural);
        assert_eq!(engine.kana, "エンジン");
        assert_eq!(engine.source, PronunciationSource::CmuDictionary);

        let voicevox =
            resolve_word_v3("VOICEVOX", &dictionary, None, PronunciationProfile::Natural);
        assert_eq!(voicevox.kana, "ボイスボックス");
        assert_ne!(voicevox.source, PronunciationSource::TechnicalOverride);
    }

    #[test]
    fn natural_v3_spec_words_are_regressions_not_mapping_overrides() {
        let dictionary = HashMap::new();
        let cases: &[(&str, &[&str])] = &[
            ("hello", &["ハロー", "ヘロー"]),
            ("world", &["ワールド"]),
            ("voice", &["ボイス"]),
            ("vox", &["ボックス"]),
            ("box", &["ボックス"]),
            ("fox", &["フォックス"]),
            ("engine", &["エンジン"]),
            ("script", &["スクリプト"]),
            ("string", &["ストリング"]),
            ("stack", &["スタック"]),
            ("thread", &["スレッド"]),
            ("cache", &["キャッシュ"]),
            ("buffer", &["バッファー"]),
            ("server", &["サーバー"]),
            ("client", &["クライアント"]),
            ("system", &["システム"]),
            ("function", &["ファンクション"]),
            ("motion", &["モーション"]),
            ("allocation", &["アロケーション"]),
            ("compiler", &["コンパイラー"]),
            ("computer", &["コンピューター"]),
            ("kernel", &["カーネル"]),
            ("network", &["ネットワーク"]),
            ("runtime", &["ランタイム"]),
            ("memory", &["メモリー", "メモリ"]),
            ("playground", &["プレイグラウンド"]),
            ("vector", &["ベクター"]),
            ("render", &["レンダー"]),
            ("shader", &["シェーダー"]),
            ("bridge", &["ブリッジ"]),
            ("match", &["マッチ"]),
            ("light", &["ライト"]),
            ("work", &["ワーク"]),
            ("bird", &["バード"]),
            ("bank", &["バンク"]),
            ("dump", &["ダンプ"]),
            ("music", &["ミュージック"]),
        ];
        for (word, expected) in cases {
            let pronunciation =
                resolve_word_v3(word, &dictionary, None, PronunciationProfile::Natural);
            assert!(
                expected.contains(&pronunciation.kana.as_str()),
                "{word}: expected one of {expected:?}, got {} from {:?}",
                pronunciation.kana,
                pronunciation.source
            );
            assert_ne!(pronunciation.source, PronunciationSource::TechnicalOverride);
        }
    }
}
