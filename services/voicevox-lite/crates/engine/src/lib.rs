#[cfg(all(target_os = "linux", target_env = "musl"))]
compile_error!(
    "Linux musl is unsupported by VOICEVOX CORE load-onnxruntime; use a GNU/glibc target"
);

mod frontend;
mod transducer;

use std::{
    collections::{HashMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, bail};
use camino::Utf8PathBuf;
use futures_util::StreamExt;
use haqumei::{Haqumei, HaqumeiOptions, WordPhonemeProsody};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, OwnedSemaphorePermit, Semaphore, mpsc};
use tracing::Instrument;
use voicevox_core::nonblocking::{
    Onnxruntime, OpenJtalk, Synthesizer, TextAnalyzer, UserDict, VoiceModelFile,
};

pub use frontend::{EnglishMode, FrontendBackend, FrontendDefaults, PronunciationProfile};
use frontend::{
    EnglishOverride, MoraPlan, MoraRole, ResolvedPronunciation, Stress, cmudict_revision,
    english_spans, haqumei_mapping_to_accent_phrases,
    haqumei_mapping_to_accent_phrases_with_owners, load_user_dictionary, normalize_english_word,
    pause_mora_with_length, resolve_word, resolve_word_v3,
};
use voicevox_core::{AccentPhrase, FRAME_RATE, StyleId, StyleType};
pub use voicevox_core::{AudioQuery, VoiceModelMeta};

const NATURAL_V2_PROFILES: &str = include_str!("../data/prosody_profiles.toml");
const NATURAL_V4_PROSODY: &str = include_str!("../data/natural_v4_prosody.toml");
const NATURAL_V5_PROSODY: &str = include_str!("../data/natural_v5_prosody.toml");
const NATURAL_V4_MAX_PHRASE_MORAS: usize = 16;

/// Returns a request error when an English transducer token exceeds its bounded input size.
pub fn english_transducer_input_error(text: &str) -> Option<String> {
    english_spans(text).into_iter().find_map(|span| {
        let normalized = normalize_english_word(&text[span.clone()]);
        let char_count = normalized.chars().count();
        (char_count > 128).then(|| {
            format!(
                "English transducer token at bytes {}..{} has {char_count} characters; the limit is 128",
                span.start,
                span.end
            )
        })
    })
}

/// Backwards-compatible alias retained for callers of the NaturalV2 frontend.
pub fn natural_v2_input_error(text: &str) -> Option<String> {
    english_transducer_input_error(text)
}

/// Local assets and inference limits used to initialize the synthesis engine.
pub struct Config {
    pub onnxruntime_path: PathBuf,
    pub open_jtalk_dict_dir: Utf8PathBuf,
    pub voice_model_paths: Vec<PathBuf>,
    /// Zero lets VOICEVOX CORE select its environment-based default.
    pub cpu_num_threads: u16,
    pub max_concurrent_inference: usize,
    pub frontend_defaults: FrontendDefaults,
    pub voicevox_user_dictionary_path: Option<PathBuf>,
    pub english_dictionary_path: Option<PathBuf>,
}

pub struct Engine {
    synthesizer: Synthesizer<OpenJtalk>,
    legacy_analyzer: OpenJtalk,
    speakers: VoiceModelMeta,
    inference_slots: Arc<Semaphore>,
    inference_capacity: usize,
    queued_inferences: AtomicUsize,
    frontend_defaults: FrontendDefaults,
    english_dictionary: HashMap<String, EnglishOverride>,
    pronunciation_cache: Mutex<PronunciationCache>,
    haqumei_pool: OnceCell<Arc<HaqumeiPool>>,
}

struct HaqumeiPool {
    workers: Vec<Arc<Mutex<Haqumei>>>,
    available_workers: AsyncMutex<mpsc::UnboundedReceiver<usize>>,
    return_worker: mpsc::UnboundedSender<usize>,
}

struct HaqumeiWorkerReturn {
    index: usize,
    sender: mpsc::UnboundedSender<usize>,
}

impl Drop for HaqumeiWorkerReturn {
    fn drop(&mut self) {
        let _ = self.sender.send(self.index);
    }
}

struct EnglishCorrection {
    word_id: usize,
    source_range: std::ops::Range<usize>,
    phrase: usize,
    moras: std::ops::Range<usize>,
    plan: Vec<MoraPlan>,
    source: &'static str,
    alignment_mode: &'static str,
    set_phrase_accent: bool,
}

struct PlannedEnglishWord {
    word_id: usize,
    source_range: std::ops::Range<usize>,
    pronunciation: ResolvedPronunciation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnglishPartOfSpeech {
    Noun,
    Adjective,
    MainVerb,
    Adverb,
    Interrogative,
    Negation,
    Demonstrative,
    Pronoun,
    Preposition,
    Conjunction,
    Auxiliary,
    Determiner,
    InfinitiveMarker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundaryKind {
    None,
    Minor,
    Comma,
    Clause,
    Sentence,
    Paragraph,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContourKind {
    Falling,
    Rising,
    Continuing,
}

#[derive(Clone, Debug)]
struct EnglishSyllableProsody {
    id: usize,
    lexical_stress: Stress,
    prominence: f32,
    mora_range: std::ops::Range<usize>,
}

#[derive(Clone, Debug)]
struct EnglishWordProsody {
    id: usize,
    source_range: std::ops::Range<usize>,
    pos: EnglishPartOfSpeech,
    syllables: Vec<EnglishSyllableProsody>,
    prominence: f32,
    contrastive: bool,
    prosodic_group_id: usize,
    boundary_after: BoundaryKind,
}

#[derive(Clone, Debug)]
struct ProsodicGroup {
    word_range: std::ops::Range<usize>,
    boundary: BoundaryKind,
    nuclear_accent: Option<usize>,
    contour: ContourKind,
    strong_boundary: bool,
}

#[derive(Clone, Debug, Default)]
struct EnglishSentenceProsody {
    words: Vec<EnglishWordProsody>,
    groups: Vec<ProsodicGroup>,
}

impl EnglishSentenceProsody {
    fn analyze(text: &str, spans: &[std::ops::Range<usize>]) -> Self {
        let mut words = spans
            .iter()
            .enumerate()
            .map(|(id, range)| {
                let token = text[range.clone()].to_ascii_lowercase();
                let next = spans
                    .get(id + 1)
                    .map(|next| text[next.clone()].to_ascii_lowercase());
                let previous = id
                    .checked_sub(1)
                    .and_then(|index| spans.get(index))
                    .map(|previous| text[previous.clone()].to_ascii_lowercase());
                let next_next = spans
                    .get(id + 2)
                    .map(|next| text[next.clone()].to_ascii_lowercase());
                let next_next_next = spans
                    .get(id + 3)
                    .map(|next| text[next.clone()].to_ascii_lowercase());
                let next_fourth = spans
                    .get(id + 4)
                    .map(|next| text[next.clone()].to_ascii_lowercase());
                let gap = spans
                    .get(id + 1)
                    .map(|next| &text[range.end..next.start])
                    .unwrap_or(&text[range.end..]);
                let mut boundary_after = boundary_from_text(gap);
                if boundary_after == BoundaryKind::None
                    && (next.as_deref().is_some_and(is_subordinating_conjunction)
                        || next.as_deref().is_some_and(|conjunction| {
                            is_coordinating_clause(
                                conjunction,
                                next_next.as_deref(),
                                next_next_next.as_deref(),
                                next_fourth.as_deref(),
                            )
                        }))
                {
                    boundary_after = BoundaryKind::Clause;
                }
                if boundary_after == BoundaryKind::None && id % 10 == 9 {
                    boundary_after = BoundaryKind::Minor;
                }
                EnglishWordProsody {
                    id,
                    source_range: range.clone(),
                    pos: classify_english_pos(&token, next.as_deref(), previous.as_deref()),
                    syllables: Vec::new(),
                    prominence: 0.0,
                    contrastive: matches!(
                        token.as_str(),
                        "not"
                            | "never"
                            | "neither"
                            | "nor"
                            | "no"
                            | "only"
                            | "but"
                            | "instead"
                            | "rather"
                            | "actually"
                            | "however"
                    ),
                    prosodic_group_id: 0,
                    boundary_after,
                }
            })
            .collect::<Vec<_>>();

        let mut groups = Vec::new();
        let mut start = 0;
        while start < words.len() {
            let end = (start..words.len())
                .find(|index| words[*index].boundary_after != BoundaryKind::None)
                .map_or(words.len(), |index| index + 1);
            let boundary = words[end - 1].boundary_after;
            let nuclear_accent = (start..end)
                .rev()
                .find(|index| is_content_word(words[*index].pos));
            let first_word = text[words[start].source_range.clone()].to_ascii_lowercase();
            let boundary_text = spans
                .get(end)
                .map(|next| &text[words[end - 1].source_range.end..next.start])
                .unwrap_or(&text[words[end - 1].source_range.end..]);
            let is_question = boundary_text.contains('?') || boundary_text.contains('？');
            let wh_question = matches!(
                first_word.as_str(),
                "who" | "what" | "when" | "where" | "why" | "how" | "which" | "whose"
            );
            let contour = match boundary {
                BoundaryKind::Comma | BoundaryKind::Clause => ContourKind::Continuing,
                BoundaryKind::Sentence if is_question && !wh_question => ContourKind::Rising,
                BoundaryKind::Sentence | BoundaryKind::Paragraph => ContourKind::Falling,
                BoundaryKind::None | BoundaryKind::Minor => ContourKind::Continuing,
            };
            let strong_boundary = boundary == BoundaryKind::Paragraph
                || boundary_text.contains('!')
                || ["!!", "??", "!?", "?!"]
                    .iter()
                    .any(|punctuation| boundary_text.contains(punctuation));
            let group_id = groups.len();
            for word in &mut words[start..end] {
                word.prosodic_group_id = group_id;
                word.prominence = english_pos_weight(word.pos);
            }
            groups.push(ProsodicGroup {
                word_range: start..end,
                boundary,
                nuclear_accent,
                contour,
                strong_boundary,
            });
            start = end;
        }

        tracing::debug!(
            words = ?words.iter().map(|word| {
                (word.id, word.source_range.clone(), word.pos, word.prosodic_group_id)
            }).collect::<Vec<_>>(),
            groups = ?groups.iter().map(|group| {
                (group.word_range.clone(), group.boundary, group.nuclear_accent, group.contour)
            }).collect::<Vec<_>>(),
            "English prosody parsed words and group boundaries before G2P"
        );

        Self { words, groups }
    }

    fn attach_plans(&mut self, resolved_words: &[PlannedEnglishWord]) {
        for word in &mut self.words {
            let Some(plan) = resolved_words
                .get(word.id)
                .and_then(|resolved| resolved.pronunciation.plan.as_ref())
            else {
                continue;
            };
            let mut by_syllable = Vec::<(usize, std::ops::Range<usize>, Stress)>::new();
            for (index, mora) in plan.iter().enumerate() {
                if !matches!(
                    mora.role,
                    MoraRole::Nucleus
                        | MoraRole::ReducedNucleus
                        | MoraRole::GlideTail
                        | MoraRole::LengthTail
                ) {
                    continue;
                }
                if let Some((_, range, stress)) = by_syllable
                    .iter_mut()
                    .find(|(id, _, _)| *id == mora.syllable_id)
                {
                    range.end = index + 1;
                    if stress_rank(mora.stress) < stress_rank(*stress) {
                        *stress = mora.stress;
                    }
                } else {
                    by_syllable.push((mora.syllable_id, index..index + 1, mora.stress));
                }
            }
            word.syllables = by_syllable
                .into_iter()
                .map(|(id, mora_range, lexical_stress)| {
                    let mut prominence = stress_weight(lexical_stress) * word.prominence;
                    if self
                        .groups
                        .get(word.prosodic_group_id)
                        .and_then(|group| group.nuclear_accent)
                        == Some(word.id)
                    {
                        prominence *= 1.2;
                    } else {
                        prominence *= 0.65;
                    }
                    EnglishSyllableProsody {
                        id,
                        lexical_stress,
                        prominence,
                        mora_range,
                    }
                })
                .collect();
            tracing::debug!(
                word_id = word.id,
                pos = ?word.pos,
                prominence = word.prominence,
                syllables = ?word.syllables.iter().map(|syllable| {
                    (syllable.id, syllable.lexical_stress, syllable.mora_range.clone(), syllable.prominence)
                }).collect::<Vec<_>>(),
                "English prosody attached lexical stress and word prominence to syllable ranges"
            );
        }
    }
}

fn boundary_from_text(text: &str) -> BoundaryKind {
    let newline_count = text.chars().filter(|character| *character == '\n').count();
    if newline_count >= 2 {
        BoundaryKind::Paragraph
    } else if text
        .chars()
        .any(|character| matches!(character, '.' | '?' | '!' | '。' | '？' | '！'))
    {
        BoundaryKind::Sentence
    } else if text
        .chars()
        .any(|character| matches!(character, ';' | ':' | '；' | '：'))
    {
        BoundaryKind::Clause
    } else if text
        .chars()
        .any(|character| matches!(character, ',' | '、' | '，'))
    {
        BoundaryKind::Comma
    } else {
        BoundaryKind::None
    }
}

fn is_subordinating_conjunction(token: &str) -> bool {
    matches!(
        token,
        "because"
            | "although"
            | "if"
            | "when"
            | "while"
            | "unless"
            | "since"
            | "though"
            | "whereas"
    )
}

fn is_coordinating_clause(
    conjunction: &str,
    possible_subject: Option<&str>,
    following: Option<&str>,
    after_following: Option<&str>,
) -> bool {
    if !matches!(conjunction, "and" | "but" | "or" | "so") {
        return false;
    }
    let Some(subject) = possible_subject else {
        return false;
    };
    if matches!(subject, "i" | "you" | "he" | "she" | "it" | "we" | "they") {
        return following.is_some_and(looks_like_verb);
    }
    if matches!(conjunction, "but" | "so")
        && matches!(
            subject,
            "the" | "a" | "an" | "this" | "that" | "these" | "those"
        )
    {
        return following.is_some_and(|noun| !looks_like_verb(noun))
            && after_following.is_some_and(looks_like_verb);
    }
    false
}

fn classify_english_pos(
    token: &str,
    next: Option<&str>,
    _previous: Option<&str>,
) -> EnglishPartOfSpeech {
    if matches!(
        token,
        "who" | "what" | "when" | "where" | "why" | "how" | "which" | "whose"
    ) {
        EnglishPartOfSpeech::Interrogative
    } else if matches!(token, "not" | "n't" | "never" | "neither" | "nor" | "no") {
        EnglishPartOfSpeech::Negation
    } else if matches!(token, "this" | "that" | "these" | "those") {
        EnglishPartOfSpeech::Demonstrative
    } else if matches!(
        token,
        "i" | "you"
            | "he"
            | "she"
            | "it"
            | "we"
            | "they"
            | "me"
            | "him"
            | "her"
            | "us"
            | "them"
            | "someone"
            | "something"
    ) {
        EnglishPartOfSpeech::Pronoun
    } else if token == "to" && next.is_some_and(looks_like_verb) {
        EnglishPartOfSpeech::InfinitiveMarker
    } else if matches!(
        token,
        "am" | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "have"
            | "has"
            | "had"
            | "do"
            | "does"
            | "did"
            | "will"
            | "would"
            | "can"
            | "could"
            | "should"
            | "may"
            | "might"
            | "must"
    ) {
        EnglishPartOfSpeech::Auxiliary
    } else if matches!(
        token,
        "the"
            | "a"
            | "an"
            | "my"
            | "your"
            | "his"
            | "its"
            | "our"
            | "their"
            | "some"
            | "any"
            | "every"
            | "each"
            | "many"
            | "much"
            | "all"
            | "both"
            | "another"
    ) {
        EnglishPartOfSpeech::Determiner
    } else if matches!(
        token,
        "and"
            | "or"
            | "but"
            | "so"
            | "because"
            | "although"
            | "if"
            | "when"
            | "while"
            | "unless"
            | "since"
            | "though"
            | "whereas"
            | "as"
    ) {
        EnglishPartOfSpeech::Conjunction
    } else if matches!(
        token,
        "of" | "in"
            | "on"
            | "at"
            | "by"
            | "for"
            | "from"
            | "with"
            | "about"
            | "over"
            | "under"
            | "after"
            | "before"
            | "between"
            | "into"
            | "through"
            | "without"
            | "against"
            | "to"
    ) {
        EnglishPartOfSpeech::Preposition
    } else if token.ends_with("ly")
        || matches!(
            token,
            "often" | "very" | "here" | "there" | "now" | "then" | "also"
        )
    {
        EnglishPartOfSpeech::Adverb
    } else if looks_like_verb(token) {
        EnglishPartOfSpeech::MainVerb
    } else if token.ends_with("ous")
        || token.ends_with("ful")
        || token.ends_with("able")
        || token.ends_with("ible")
        || token.ends_with("ive")
        || token.ends_with("al")
        || token.ends_with("less")
        || matches!(
            token,
            "good" | "bad" | "new" | "old" | "small" | "large" | "fast" | "slow" | "long" | "short"
        )
    {
        EnglishPartOfSpeech::Adjective
    } else {
        EnglishPartOfSpeech::Noun
    }
}

fn looks_like_verb(token: &str) -> bool {
    token.ends_with("ing")
        || token.ends_with("ed")
        || matches!(
            token,
            "am" | "is" | "are" | "was" | "were" | "has" | "have" | "had" | "do" | "does" | "did"
        )
        || matches!(
            token,
            "say"
                | "make"
                | "go"
                | "know"
                | "think"
                | "take"
                | "see"
                | "come"
                | "want"
                | "use"
                | "find"
                | "give"
                | "tell"
                | "work"
                | "call"
                | "try"
                | "ask"
                | "need"
                | "feel"
                | "become"
                | "leave"
                | "put"
                | "keep"
                | "let"
                | "begin"
                | "seem"
                | "help"
                | "show"
                | "hear"
                | "play"
                | "run"
                | "move"
                | "live"
                | "believe"
                | "bring"
                | "happen"
                | "write"
                | "provide"
                | "sit"
                | "stand"
                | "lose"
                | "pay"
                | "meet"
                | "include"
                | "continue"
                | "set"
                | "learn"
                | "change"
                | "lead"
                | "understand"
                | "watch"
                | "follow"
                | "stop"
                | "create"
                | "speak"
                | "read"
                | "allow"
                | "add"
                | "open"
                | "walk"
                | "win"
                | "offer"
                | "remember"
                | "love"
                | "consider"
                | "appear"
                | "buy"
                | "wait"
                | "serve"
                | "die"
                | "send"
                | "expect"
                | "build"
                | "stay"
                | "fall"
                | "cut"
                | "reach"
                | "kill"
                | "remain"
                | "render"
                | "compile"
                | "cache"
                | "buffer"
                | "allocate"
        )
        || token.strip_suffix('s').is_some_and(|stem| {
            matches!(
                stem,
                "say"
                    | "make"
                    | "go"
                    | "know"
                    | "think"
                    | "take"
                    | "see"
                    | "come"
                    | "want"
                    | "use"
                    | "find"
                    | "give"
                    | "tell"
                    | "work"
                    | "call"
                    | "try"
                    | "ask"
                    | "need"
                    | "feel"
                    | "help"
                    | "show"
                    | "hear"
                    | "move"
                    | "live"
                    | "bring"
                    | "write"
                    | "provide"
                    | "lose"
                    | "pay"
                    | "meet"
                    | "continue"
                    | "learn"
                    | "change"
                    | "lead"
                    | "understand"
                    | "watch"
                    | "follow"
                    | "stop"
                    | "create"
                    | "speak"
                    | "read"
                    | "allow"
                    | "add"
                    | "open"
                    | "walk"
                    | "win"
                    | "offer"
                    | "remember"
                    | "love"
                    | "consider"
                    | "appear"
                    | "buy"
                    | "wait"
                    | "serve"
                    | "send"
                    | "expect"
                    | "build"
                    | "stay"
                    | "fall"
                    | "run"
                    | "play"
                    | "reach"
                    | "kill"
                    | "remain"
                    | "render"
                    | "compile"
                    | "cache"
                    | "buffer"
                    | "allocate"
            )
        })
}

fn is_content_word(pos: EnglishPartOfSpeech) -> bool {
    matches!(
        pos,
        EnglishPartOfSpeech::Noun
            | EnglishPartOfSpeech::Adjective
            | EnglishPartOfSpeech::MainVerb
            | EnglishPartOfSpeech::Adverb
            | EnglishPartOfSpeech::Interrogative
            | EnglishPartOfSpeech::Negation
            | EnglishPartOfSpeech::Demonstrative
    )
}

fn english_pos_weight(pos: EnglishPartOfSpeech) -> f32 {
    match pos {
        EnglishPartOfSpeech::Noun => 1.0,
        EnglishPartOfSpeech::Adjective | EnglishPartOfSpeech::MainVerb => 0.90,
        EnglishPartOfSpeech::Adverb => 0.80,
        EnglishPartOfSpeech::Interrogative | EnglishPartOfSpeech::Negation => 0.85,
        EnglishPartOfSpeech::Demonstrative => 0.55,
        EnglishPartOfSpeech::Pronoun => 0.35,
        EnglishPartOfSpeech::Preposition => 0.30,
        EnglishPartOfSpeech::Conjunction | EnglishPartOfSpeech::Auxiliary => 0.25,
        EnglishPartOfSpeech::Determiner | EnglishPartOfSpeech::InfinitiveMarker => 0.10,
    }
}

fn stress_weight(stress: Stress) -> f32 {
    match stress {
        Stress::Primary => 1.0,
        Stress::Secondary => 0.5,
        Stress::Unstressed | Stress::Unknown => 0.0,
    }
}

fn stress_rank(stress: Stress) -> u8 {
    match stress {
        Stress::Primary => 0,
        Stress::Secondary => 1,
        Stress::Unstressed => 2,
        Stress::Unknown => 3,
    }
}

fn suppress_weak_word_closures(words: &mut [PlannedEnglishWord], prosody: &EnglishSentenceProsody) {
    for word in words {
        let Some(metadata) = prosody.words.get(word.word_id) else {
            continue;
        };
        let weak_word = english_pos_weight(metadata.pos) <= 0.35;
        let Some(plan) = word.pronunciation.plan.as_mut() else {
            continue;
        };
        let before = plan.len();
        plan.retain(|mora| {
            mora.role != MoraRole::SpecialClosure
                || (!weak_word && !is_voiced_closure_rule(&mora.rule_id))
        });
        if plan.len() != before {
            word.pronunciation.kana = plan.iter().map(|mora| mora.text.as_str()).collect();
            tracing::debug!(
                word_id = word.word_id,
                pos = ?metadata.pos,
                removed_closures = before - plan.len(),
                "English prosody suppressed weak or voiced closure moras"
            );
        }
    }
}

fn is_voiced_closure_rule(rule_id: &str) -> bool {
    rule_id
        .split('_')
        .any(|phone| matches!(phone, "B" | "D" | "G" | "JH" | "V" | "Z" | "DH"))
}

fn is_english_boundary_only(text: &str) -> bool {
    text.chars()
        .all(|character| character.is_whitespace() || !character.is_alphanumeric())
}

fn v4_chunk_word_count(corrections: &[EnglishCorrection], phrase_count: usize) -> usize {
    let Some(phrase) = phrase_count.checked_sub(1) else {
        return 0;
    };
    corrections
        .iter()
        .filter(|correction| correction.phrase == phrase)
        .count()
}

fn apply_v4_preinference_boundaries(
    phrases: &mut [AccentPhrase],
    words: &[PlannedEnglishWord],
    word_phrase_ranges: &[(usize, std::ops::Range<usize>)],
    prosody: &EnglishSentenceProsody,
    text: &str,
) {
    for word in &prosody.words {
        let Some((_, phrase_range)) = word_phrase_ranges
            .iter()
            .find(|(word_id, _)| *word_id == word.id)
        else {
            continue;
        };
        let Some(phrase_index) = phrase_range.end.checked_sub(1) else {
            continue;
        };
        let Some(phrase) = phrases.get_mut(phrase_index) else {
            continue;
        };
        let group = prosody.groups.get(word.prosodic_group_id);
        let is_group_end = group.is_some_and(|group| group.word_range.end == word.id + 1);
        if is_group_end
            && word.boundary_after == BoundaryKind::Sentence
            && group.is_some_and(|group| group.contour == ContourKind::Rising)
        {
            phrase.is_interrogative = true;
        }
        let configured = match word.boundary_after {
            BoundaryKind::None => None,
            BoundaryKind::Minor => Some(v4_f32("pause.minor", 0.04)),
            BoundaryKind::Comma => Some(v4_f32("pause.comma", 0.12)),
            BoundaryKind::Clause => Some(v4_f32("pause.clause", 0.16)),
            BoundaryKind::Sentence => Some(v4_f32("pause.sentence", 0.28)),
            BoundaryKind::Paragraph => Some(v4_f32("pause.paragraph", 0.50)),
        };
        let Some(mut pause_seconds) = configured else {
            continue;
        };
        let final_english_word = word.id + 1 == words.len();
        let trailing_text = text.get(word.source_range.end..).unwrap_or_default();
        let terminal = final_english_word && is_english_boundary_only(trailing_text);
        if terminal {
            pause_seconds =
                (pause_seconds - v4_f32("pause.terminal_post_phoneme_length", 0.10)).max(0.025);
        }
        phrase.pause_mora = Some(pause_mora_with_length(pause_seconds));
        tracing::debug!(
            word_id = word.id,
            boundary = ?word.boundary_after,
            pause_ms = (pause_seconds * 1000.0) as u32,
            terminal,
            "English prosody set a boundary pause before CORE inference"
        );
    }
}

#[derive(Default)]
struct PronunciationCache {
    entries: HashMap<(String, EnglishMode, u64, Option<usize>), ResolvedPronunciation>,
    lru: VecDeque<(String, EnglishMode, u64, Option<usize>)>,
}

impl PronunciationCache {
    const CAPACITY: usize = 512;

    fn get(
        &mut self,
        key: &(String, EnglishMode, u64, Option<usize>),
    ) -> Option<ResolvedPronunciation> {
        let value = self.entries.get(key)?.clone();
        if let Some(index) = self.lru.iter().position(|entry| entry == key)
            && let Some(key) = self.lru.remove(index)
        {
            self.lru.push_back(key);
        }
        Some(value)
    }

    fn insert(
        &mut self,
        key: (String, EnglishMode, u64, Option<usize>),
        value: ResolvedPronunciation,
    ) {
        if !self.entries.contains_key(&key) {
            self.lru.push_back(key.clone());
        }
        self.entries.insert(key, value);
        while self.entries.len() > Self::CAPACITY {
            if let Some(expired) = self.lru.pop_front() {
                self.entries.remove(&expired);
            }
        }
    }
}

enum HaqumeiAnalysis {
    AccentPhrases(Vec<AccentPhrase>),
    Mapping(Vec<WordPhonemeProsody>),
    KanaFallback(String),
}

impl HaqumeiPool {
    fn new(worker_count: usize) -> anyhow::Result<Self> {
        let options = HaqumeiOptions {
            predict_nani: false,
            predict_kana_english: false,
            use_allophones: false,
            ..HaqumeiOptions::default()
        };
        let workers = (0..worker_count.max(1))
            .map(|_| Haqumei::with_options(options).map(Mutex::new).map(Arc::new))
            .collect::<Result<Vec<_>, _>>()?;
        let (return_worker, available_workers) = mpsc::unbounded_channel();
        for index in 0..workers.len() {
            return_worker
                .send(index)
                .map_err(|_| anyhow::anyhow!("Haqumei worker queue closed during startup"))?;
        }
        Ok(Self {
            available_workers: AsyncMutex::new(available_workers),
            return_worker,
            workers,
        })
    }

    async fn analyze(
        &self,
        text: String,
        preserve_mapping: bool,
    ) -> anyhow::Result<HaqumeiAnalysis> {
        let index = self
            .available_workers
            .lock()
            .await
            .recv()
            .await
            .context("Haqumei worker pool is closed")?;
        let worker = Arc::clone(&self.workers[index]);
        let return_worker = self.return_worker.clone();
        tokio::task::spawn_blocking(move || {
            let _return_worker = HaqumeiWorkerReturn {
                index,
                sender: return_worker,
            };
            let mut worker = worker
                .lock()
                .map_err(|_| anyhow::anyhow!("Haqumei worker lock was poisoned"))?;
            let mapping = worker.g2p_mapping_prosody(&text)?;
            if preserve_mapping {
                return Ok(HaqumeiAnalysis::Mapping(mapping));
            }
            match haqumei_mapping_to_accent_phrases(mapping) {
                Ok(phrases) => Ok(HaqumeiAnalysis::AccentPhrases(phrases)),
                Err(error) => {
                    let reading = worker.g2k(&text)?;
                    tracing::warn!(
                        fallback_reason = %error,
                        alignment_mode = "kana_fallback",
                        "Haqumei labels could not be adapted; using its kana reading"
                    );
                    Ok(HaqumeiAnalysis::KanaFallback(reading))
                }
            }
        })
        .await
        .context("Haqumei worker panicked")?
    }
}

impl Engine {
    pub async fn new(config: Config) -> anyhow::Result<Self> {
        if config.voice_model_paths.is_empty() {
            bail!("at least one .vvm voice model is required");
        }
        if config.max_concurrent_inference == 0 {
            bail!("max_concurrent_inference must be greater than zero");
        }
        anyhow::ensure!(
            config.frontend_defaults.haqumei_english_mode != EnglishMode::Legacy,
            "Haqumei cannot use the legacy English mode"
        );

        let voicevox_user_dictionary = UserDict::new();
        if let Some(path) = config.voicevox_user_dictionary_path.as_ref()
            && path.is_file()
        {
            voicevox_user_dictionary.load(path).await.with_context(|| {
                format!("failed to load VOICEVOX user dictionary {}", path.display())
            })?;
        }
        let mut english_dictionary = voicevox_english_overrides(&voicevox_user_dictionary);
        if let Some(path) = config.english_dictionary_path {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read English dictionary {}", path.display()))?;
            english_dictionary.extend(
                load_user_dictionary(&text)
                    .with_context(|| format!("invalid English dictionary {}", path.display()))?,
            );
        }
        let frontend_defaults = config.frontend_defaults;

        let initialization_started = Instant::now();
        let onnxruntime = Onnxruntime::load_once()
            .filename(config.onnxruntime_path.into_os_string())
            .perform()
            .await
            .context("failed to load ONNX Runtime")?;

        let open_jtalk = OpenJtalk::new(config.open_jtalk_dict_dir)
            .await
            .context("failed to load the Open JTalk dictionary")?;
        let user_dictionary_words = voicevox_user_dictionary.with_words(|words| words.len());
        if user_dictionary_words > 0 {
            open_jtalk
                .use_user_dict(&voicevox_user_dictionary)
                .await
                .context("failed to apply the VOICEVOX user dictionary")?;
            tracing::info!(user_dictionary_words, "VOICEVOX user dictionary loaded");
        }
        let legacy_analyzer = open_jtalk.clone();

        let synthesizer = Synthesizer::builder(onnxruntime)
            .text_analyzer(open_jtalk)
            .cpu_num_threads(config.cpu_num_threads)
            .build()
            .context("failed to initialize VOICEVOX CORE")?;

        let model_count = config.voice_model_paths.len();
        for path in config.voice_model_paths {
            let model = VoiceModelFile::open(&path)
                .await
                .with_context(|| format!("failed to open voice model {}", path.display()))?;
            synthesizer
                .load_voice_model(&model)
                .perform()
                .await
                .with_context(|| format!("failed to load voice model {}", path.display()))?;
        }

        let speakers = synthesizer.metas();
        let speaker_count = speakers.len();
        let style_count = speakers
            .iter()
            .map(|speaker| speaker.styles.len())
            .sum::<usize>();
        tracing::info!(
            model_count,
            speaker_count,
            style_count,
            elapsed_ms = initialization_started.elapsed().as_millis() as u64,
            "VOICEVOX CORE ready"
        );
        Ok(Self {
            synthesizer,
            legacy_analyzer,
            speakers,
            inference_slots: Arc::new(Semaphore::new(config.max_concurrent_inference)),
            inference_capacity: config.max_concurrent_inference,
            queued_inferences: AtomicUsize::new(0),
            frontend_defaults,
            english_dictionary,
            pronunciation_cache: Mutex::default(),
            haqumei_pool: OnceCell::new(),
        })
    }

    pub fn frontend_defaults(&self) -> FrontendDefaults {
        self.frontend_defaults
    }

    pub async fn audio_query(&self, text: &str, style_id: u32) -> anyhow::Result<AudioQuery> {
        let permit = self.acquire_inference_slot("audio_query").await?;
        let result = async {
            let mut query = self
                .synthesizer
                .create_audio_query(text, StyleId::new(style_id))
                .await
                .context("failed to create AudioQuery")?;
            query.kana = Some(create_kana(&query.accent_phrases));
            Ok::<_, anyhow::Error>(query)
        }
        .await;
        drop(permit);
        result
    }

    pub async fn audio_query_from_kana(
        &self,
        kana: &str,
        style_id: u32,
    ) -> anyhow::Result<AudioQuery> {
        let permit = self.acquire_inference_slot("audio_query_from_kana").await?;
        let result = async {
            let mut query = self
                .synthesizer
                .create_audio_query_from_kana(kana, StyleId::new(style_id))
                .await
                .context("failed to create AudioQuery from kana")?;
            query.kana = Some(create_kana(&query.accent_phrases));
            Ok::<_, anyhow::Error>(query)
        }
        .await;
        drop(permit);
        result
    }

    async fn audio_query_from_phrases(
        &self,
        phrases: &[AccentPhrase],
        style_id: u32,
        operation: &'static str,
    ) -> anyhow::Result<AudioQuery> {
        let permit = self.acquire_inference_slot(operation).await?;
        let result = self
            .synthesizer
            .replace_mora_data(phrases, StyleId::new(style_id))
            .await
            .context("failed to infer AccentPhrases");
        drop(permit);
        let inferred_phrases = result?;
        let inferred_prosody = inferred_phrases
            .iter()
            .map(|phrase| {
                phrase
                    .moras
                    .iter()
                    .map(|mora| {
                        (
                            mora.text.as_str(),
                            mora.vowel_length.get(),
                            mora.pitch.get(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        tracing::debug!(
            operation,
            phrase_count = inferred_phrases.len(),
            core_prosody = ?inferred_prosody,
            "CORE inferred mora duration and pitch"
        );
        let mut query = AudioQuery::from_accent_phrases(inferred_phrases);
        query.kana = Some(create_kana(&query.accent_phrases));
        query
            .validate()
            .context("CORE returned an invalid AudioQuery")?;
        Ok(query)
    }

    pub async fn audio_query_with_frontend(
        &self,
        text: &str,
        style_id: u32,
        backend: FrontendBackend,
        mode: EnglishMode,
    ) -> anyhow::Result<AudioQuery> {
        self.audio_query_with_frontend_profile(
            text,
            style_id,
            backend,
            mode,
            PronunciationProfile::Natural,
        )
        .await
    }

    pub async fn audio_query_with_frontend_profile(
        &self,
        text: &str,
        style_id: u32,
        backend: FrontendBackend,
        mode: EnglishMode,
        profile: PronunciationProfile,
    ) -> anyhow::Result<AudioQuery> {
        if backend == FrontendBackend::Legacy
            && matches!(mode, EnglishMode::Legacy | EnglishMode::Off)
        {
            return self.audio_query(text, style_id).await;
        }
        if backend == FrontendBackend::Haqumei && mode == EnglishMode::Legacy {
            bail!("Haqumei does not support legacy English mode");
        }
        if mode == EnglishMode::Off {
            return match backend {
                FrontendBackend::Legacy => self.audio_query(text, style_id).await,
                FrontendBackend::Haqumei => self.haqumei_audio_query(text, style_id).await,
            };
        }

        if matches!(
            mode,
            EnglishMode::NaturalV2
                | EnglishMode::NaturalV3
                | EnglishMode::NaturalV4
                | EnglishMode::NaturalV5
        ) && let Some(error) = english_transducer_input_error(text)
        {
            bail!(error);
        }
        let spans = english_spans(text);
        if spans.is_empty() {
            return match backend {
                FrontendBackend::Legacy => self.audio_query(text, style_id).await,
                FrontendBackend::Haqumei => self.haqumei_audio_query(text, style_id).await,
            };
        }

        let has_sentence_prosody = matches!(mode, EnglishMode::NaturalV4 | EnglishMode::NaturalV5);
        let mut sentence_prosody =
            has_sentence_prosody.then(|| EnglishSentenceProsody::analyze(text, &spans));

        let mut words = spans
            .iter()
            .enumerate()
            .map(|(word_id, span)| PlannedEnglishWord {
                word_id,
                source_range: span.clone(),
                pronunciation: self.resolve_english_word(
                    &text[span.clone()],
                    mode,
                    preferred_variant(text, span),
                    profile,
                ),
            })
            .collect::<Vec<_>>();
        if let Some(prosody) = &mut sentence_prosody {
            suppress_weak_word_closures(&mut words, prosody);
            prosody.attach_plans(&words);
        }
        let mut alignment_fallback = None;
        if backend == FrontendBackend::Haqumei && !has_sentence_prosody {
            if words.iter().all(|word| word.pronunciation.plan.is_some()) {
                let (full_context, reason) = self
                    .haqumei_full_context_query(text, style_id, &words, mode)
                    .await?;
                alignment_fallback = reason;
                if let Some((mut query, corrections)) = full_context {
                    for word in &words {
                        log_english_resolution(
                            word,
                            &text[word.source_range.clone()],
                            mode,
                            "full_context",
                            None,
                        );
                    }
                    if !corrections.is_empty() {
                        apply_english_corrections(&mut query, &corrections, mode)?;
                    }
                    query
                        .validate()
                        .context("invalid AudioQuery after frontend processing")?;
                    return Ok(query);
                }
            } else {
                alignment_fallback = Some("pronunciation_has_no_phone_plan");
            }
        } else if backend == FrontendBackend::Haqumei {
            alignment_fallback = Some(if mode == EnglishMode::NaturalV5 {
                "natural_v5_grouped_core_phrases"
            } else {
                "natural_v4_grouped_core_phrases"
            });
        }

        let mut combined = Vec::new();
        let mut corrections = Vec::<EnglishCorrection>::new();
        let mut word_phrase_ranges = Vec::<(usize, std::ops::Range<usize>)>::new();
        let mut cursor = 0;
        for word in &words {
            let span = &word.source_range;
            if cursor < span.start {
                let gap_text = &text[cursor..span.start];
                if !has_sentence_prosody || !is_english_boundary_only(gap_text) {
                    self.append_frontend_segment(&mut combined, gap_text, backend)
                        .await?;
                }
            }

            let pronunciation = &word.pronunciation;
            log_english_resolution(
                word,
                &text[span.clone()],
                mode,
                "split_safe",
                alignment_fallback.or_else(|| {
                    (pronunciation.source == frontend::PronunciationSource::SpellingFallback)
                        .then_some("spelling_fallback")
                }),
            );
            anyhow::ensure!(
                !pronunciation.kana.is_empty(),
                "English resolver returned an empty pronunciation"
            );

            let group_id = sentence_prosody
                .as_ref()
                .and_then(|prosody| prosody.words.get(word.word_id))
                .map(|word| word.prosodic_group_id);
            let gap = word_phrase_ranges
                .last()
                .and_then(|(previous_id, _)| words.get(*previous_id))
                .map(|previous| &text[previous.source_range.end..span.start]);
            let join_v4_chunk = has_sentence_prosody
                && word.pronunciation.plan.is_some()
                && group_id.is_some()
                && gap.is_some_and(|gap| !gap.is_empty() && gap.chars().all(char::is_whitespace))
                && sentence_prosody.as_ref().is_some_and(|prosody| {
                    let previous_group = word_phrase_ranges.last().and_then(|(previous_id, _)| {
                        prosody
                            .words
                            .get(*previous_id)
                            .map(|word| word.prosodic_group_id)
                    });
                    previous_group == group_id
                })
                && word_phrase_ranges
                    .last()
                    .and_then(|(previous_id, _)| corrections.last().map(|c| (*previous_id, c)))
                    .is_some_and(|(previous_id, correction)| {
                        correction.word_id == previous_id && correction.phrase + 1 == combined.len()
                    })
                && v4_chunk_word_count(&corrections, combined.len()) < 4;
            let join_v4_chunk = join_v4_chunk
                && combined.last().is_some_and(|phrase| {
                    phrase.moras.len() + word.pronunciation.plan.as_ref().map_or(0, Vec::len)
                        <= NATURAL_V4_MAX_PHRASE_MORAS
                });
            let phrase_start = if join_v4_chunk {
                combined.len().saturating_sub(1)
            } else {
                combined.len()
            };
            let direct_phrase =
                pronunciation
                    .plan
                    .as_ref()
                    .and_then(|plan| match accent_phrase_from_plan(plan) {
                        Ok(phrase) => Some(phrase),
                        Err(error) => {
                            tracing::warn!(
                                word_id = word.word_id,
                                source_range = %format!("{}..{}", span.start, span.end),
                                fallback_reason = %error,
                                alignment_mode = "split_safe",
                                "English mora plan rejected; using its kana reading"
                            );
                            None
                        }
                    });
            let used_direct_plan = direct_phrase.is_some();
            if let Some(phrase) = direct_phrase {
                if join_v4_chunk && let Some(target) = combined.get_mut(phrase_start) {
                    target.moras.extend(phrase.moras);
                    target.is_interrogative = phrase.is_interrogative;
                } else {
                    combined.push(phrase);
                }
            } else {
                self.append_frontend_segment(&mut combined, &pronunciation.kana, backend)
                    .await?;
            }
            let phrase_end = combined.len();
            word_phrase_ranges.push((word.word_id, phrase_start..phrase_end));
            if matches!(
                mode,
                EnglishMode::Kana
                    | EnglishMode::NaturalV1
                    | EnglishMode::NaturalV2
                    | EnglishMode::NaturalV3
                    | EnglishMode::NaturalV4
                    | EnglishMode::NaturalV5
            ) && used_direct_plan
                && let Some(plan) = pronunciation.plan.clone()
            {
                let mora_start = if join_v4_chunk {
                    combined[phrase_start]
                        .moras
                        .len()
                        .saturating_sub(plan.len())
                } else {
                    0
                };
                if phrase_end == phrase_start + 1
                    && combined[phrase_start].moras.len() >= mora_start + plan.len()
                {
                    corrections.push(EnglishCorrection {
                        word_id: word.word_id,
                        source_range: span.clone(),
                        phrase: phrase_start,
                        moras: mora_start..mora_start + plan.len(),
                        plan,
                        source: pronunciation.source.as_str(),
                        alignment_mode: "split_safe",
                        set_phrase_accent: !has_sentence_prosody,
                    });
                } else {
                    tracing::debug!(
                        word_id = word.word_id,
                        source_range = %format!("{}..{}", span.start, span.end),
                        pronunciation_source = pronunciation.source.as_str(),
                        alignment_mode = "split_safe",
                        "English correction skipped because the plan did not map to one phrase"
                    );
                }
            }
            cursor = span.end;
        }
        if cursor < text.len() {
            let tail = &text[cursor..];
            if !has_sentence_prosody || !is_english_boundary_only(tail) {
                self.append_frontend_segment(&mut combined, tail, backend)
                    .await?;
            }
        }

        if !has_sentence_prosody
            && text
                .trim_end()
                .chars()
                .next_back()
                .is_some_and(|character| matches!(character, '?' | '？'))
            && let Some(phrase) = combined.last_mut()
        {
            phrase.is_interrogative = true;
        }

        if separates_english_words(mode) {
            apply_split_safe_english_word_pauses(&mut combined, &words, &word_phrase_ranges, text);
        }
        if let Some(prosody) = &sentence_prosody {
            apply_v4_preinference_boundaries(
                &mut combined,
                &words,
                &word_phrase_ranges,
                prosody,
                text,
            );
        }

        let mut query = self
            .audio_query_from_phrases(&combined, style_id, "split_safe_audio_query")
            .await?;
        if has_sentence_prosody {
            if let Some(prosody) = &sentence_prosody {
                apply_natural_sentence_prosody(&mut query, &corrections, prosody, mode)?;
            }
        } else if !corrections.is_empty() {
            apply_english_corrections(&mut query, &corrections, mode)?;
        }
        query
            .validate()
            .context("invalid AudioQuery after frontend processing")?;
        Ok(query)
    }

    async fn haqumei_full_context_query(
        &self,
        text: &str,
        style_id: u32,
        words: &[PlannedEnglishWord],
        mode: EnglishMode,
    ) -> anyhow::Result<(
        Option<(AudioQuery, Vec<EnglishCorrection>)>,
        Option<&'static str>,
    )> {
        let Some((prepared, prepared_spans, prepared_char_count)) =
            prepare_haqumei_text(text, words)
        else {
            return Ok((None, Some("input_normalization_may_shift_spans")));
        };
        let pool = self.haqumei_workers().await?;
        let mapping = match pool.analyze(prepared, true).await? {
            HaqumeiAnalysis::Mapping(mapping) => mapping,
            HaqumeiAnalysis::AccentPhrases(_) | HaqumeiAnalysis::KanaFallback(_) => {
                return Ok((None, Some("full_context_mapping_unavailable")));
            }
        };
        let mut alignment = match haqumei_mapping_to_accent_phrases_with_owners(
            mapping,
            &prepared_spans,
            prepared_char_count,
        ) {
            Ok(alignment) => alignment,
            Err(error) => {
                tracing::debug!(
                    fallback_reason = %error,
                    alignment_mode = "split_safe",
                    "Haqumei word-to-mora mapping was ambiguous"
                );
                return Ok((None, Some("word_mapping_not_exact")));
            }
        };
        if alignment.phrases.len() != alignment.mora_owners.len()
            || alignment
                .phrases
                .iter()
                .zip(&alignment.mora_owners)
                .any(|(phrase, owners)| phrase.moras.len() != owners.len())
        {
            return Ok((None, Some("mora_owner_shape_mismatch")));
        }
        tracing::debug!(
            english_words = words.len(),
            phrase_moras = ?alignment.phrases.iter().map(|phrase| {
                phrase.moras.iter().map(|mora| mora.text.as_str()).collect::<String>()
            }).collect::<Vec<_>>(),
            mora_owners = ?alignment.mora_owners,
            "Haqumei mapped the prepared English text to morae"
        );

        if separates_english_words(mode) {
            apply_english_word_pauses(&mut alignment, words, text);
        }

        let mut corrections = Vec::new();
        for word in words {
            let Some(plan) = word.pronunciation.plan.as_ref() else {
                return Ok((None, Some("pronunciation_has_no_phone_plan")));
            };
            let positions = alignment
                .mora_owners
                .iter()
                .enumerate()
                .flat_map(|(phrase_index, owners)| {
                    owners
                        .iter()
                        .enumerate()
                        .filter_map(move |(mora_index, owner)| {
                            (*owner == Some(word.word_id)).then_some((phrase_index, mora_index))
                        })
                })
                .collect::<Vec<_>>();
            let Some(&(phrase, first_mora)) = positions.first() else {
                return Ok((None, Some("english_moras_not_mapped")));
            };
            if positions.len() != plan.len()
                || positions
                    .iter()
                    .enumerate()
                    .any(|(offset, (found_phrase, found_mora))| {
                        *found_phrase != phrase || *found_mora != first_mora + offset
                    })
            {
                return Ok((None, Some("mora_alignment_not_exact")));
            }
            let Some(moras) = alignment
                .phrases
                .get(phrase)
                .and_then(|phrase| phrase.moras.get(first_mora..first_mora + plan.len()))
            else {
                return Ok((None, Some("mora_alignment_out_of_bounds")));
            };
            if moras
                .iter()
                .zip(plan)
                .any(|(mora, planned)| mora.text != planned.text)
            {
                return Ok((None, Some("mora_alignment_not_exact")));
            }
            if matches!(
                mode,
                EnglishMode::NaturalV1 | EnglishMode::NaturalV2 | EnglishMode::NaturalV3
            ) {
                let phrase_is_exclusively_this_word = alignment.mora_owners[phrase]
                    .iter()
                    .all(|owner| *owner == Some(word.word_id));
                corrections.push(EnglishCorrection {
                    word_id: word.word_id,
                    source_range: word.source_range.clone(),
                    phrase,
                    moras: first_mora..first_mora + plan.len(),
                    plan: plan.clone(),
                    source: word.pronunciation.source.as_str(),
                    alignment_mode: "full_context",
                    set_phrase_accent: matches!(
                        mode,
                        EnglishMode::NaturalV2 | EnglishMode::NaturalV3
                    ) && phrase_is_exclusively_this_word,
                });
            }
        }

        let query = self
            .audio_query_from_phrases(&alignment.phrases, style_id, "haqumei_audio_query")
            .await?;
        Ok((Some((query, corrections)), None))
    }

    async fn append_frontend_segment(
        &self,
        combined: &mut Vec<AccentPhrase>,
        text: &str,
        backend: FrontendBackend,
    ) -> anyhow::Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let phrases = match backend {
            FrontendBackend::Legacy => self
                .legacy_analyzer
                .analyze(text)
                .await
                .context("failed to analyze legacy text segment")?,
            FrontendBackend::Haqumei => self.haqumei_accent_phrases(text).await?,
        };
        combined.extend(phrases);
        Ok(())
    }

    async fn haqumei_workers(&self) -> anyhow::Result<&Arc<HaqumeiPool>> {
        let worker_count = self.inference_capacity.clamp(1, 4);
        self.haqumei_pool
            .get_or_try_init(|| async move {
                let pool = tokio::task::spawn_blocking(move || HaqumeiPool::new(worker_count))
                    .await
                    .context("Haqumei worker initialization panicked")??;
                tracing::info!(worker_count, "Haqumei frontend ready");
                Ok::<_, anyhow::Error>(Arc::new(pool))
            })
            .await
    }

    fn resolve_english_word(
        &self,
        word: &str,
        mode: EnglishMode,
        preferred_variant: Option<usize>,
        profile: PronunciationProfile,
    ) -> ResolvedPronunciation {
        let map_revision = if mode == EnglishMode::NaturalV2 {
            let mut revision = DefaultHasher::new();
            "natural_v2".hash(&mut revision);
            cmudict_revision().hash(&mut revision);
            include_str!("../data/mora_inventory.json").hash(&mut revision);
            include_str!("../data/phonetic_weights.toml").hash(&mut revision);
            NATURAL_V2_PROFILES.hash(&mut revision);
            revision.finish()
        } else if matches!(
            mode,
            EnglishMode::NaturalV3 | EnglishMode::NaturalV4 | EnglishMode::NaturalV5
        ) {
            let mut revision = DefaultHasher::new();
            mode.as_str().hash(&mut revision);
            if mode == EnglishMode::NaturalV3 {
                profile.hash(&mut revision);
            }
            cmudict_revision().hash(&mut revision);
            include_str!("../data/mora_inventory.json").hash(&mut revision);
            include_str!("../data/phonetic_v3_mora_extensions.json").hash(&mut revision);
            include_str!("../data/phonetic_v3_weights.toml").hash(&mut revision);
            if mode == EnglishMode::NaturalV4 {
                NATURAL_V4_PROSODY.hash(&mut revision);
            }
            if mode == EnglishMode::NaturalV5 {
                NATURAL_V5_PROSODY.hash(&mut revision);
            }
            revision.finish()
        } else {
            1
        };
        let key = (word.to_owned(), mode, map_revision, preferred_variant);
        if let Ok(mut cache) = self.pronunciation_cache.lock()
            && let Some(pronunciation) = cache.get(&key)
        {
            return pronunciation;
        }
        let pronunciation = if matches!(
            mode,
            EnglishMode::NaturalV3 | EnglishMode::NaturalV4 | EnglishMode::NaturalV5
        ) {
            resolve_word_v3(
                word,
                &self.english_dictionary,
                preferred_variant,
                if matches!(mode, EnglishMode::NaturalV4 | EnglishMode::NaturalV5) {
                    PronunciationProfile::Natural
                } else {
                    profile
                },
            )
        } else {
            resolve_word(
                word,
                &self.english_dictionary,
                preferred_variant,
                mode == EnglishMode::NaturalV2,
            )
        };
        if let Ok(mut cache) = self.pronunciation_cache.lock() {
            cache.insert(key, pronunciation.clone());
        }
        pronunciation
    }

    async fn haqumei_audio_query(&self, text: &str, style_id: u32) -> anyhow::Result<AudioQuery> {
        let phrases = self.haqumei_accent_phrases(text).await?;
        self.audio_query_from_phrases(&phrases, style_id, "haqumei_audio_query")
            .await
    }

    async fn haqumei_accent_phrases(&self, text: &str) -> anyhow::Result<Vec<AccentPhrase>> {
        let analysis = self
            .haqumei_workers()
            .await?
            .analyze(text.to_owned(), false)
            .await?;
        let phrases = match analysis {
            HaqumeiAnalysis::AccentPhrases(phrases) => phrases,
            HaqumeiAnalysis::KanaFallback(reading) => {
                return self
                    .legacy_analyzer
                    .analyze(&reading)
                    .await
                    .context("failed to analyze Haqumei kana fallback");
            }
            HaqumeiAnalysis::Mapping(_) => unreachable!(),
        };
        Ok(phrases)
    }

    pub async fn synthesis(
        &self,
        query: &AudioQuery,
        style_id: u32,
        enable_interrogative_upspeak: bool,
    ) -> anyhow::Result<Vec<u8>> {
        query.validate().context("invalid AudioQuery")?;
        let permit = self.acquire_inference_slot("synthesis").await?;
        let result = self
            .synthesizer
            .synthesis(query, StyleId::new(style_id))
            .enable_interrogative_upspeak(enable_interrogative_upspeak)
            .perform()
            .await
            .context("failed to synthesize WAV");
        drop(permit);
        result
    }

    pub async fn streaming_synthesis(
        self: Arc<Self>,
        query: AudioQuery,
        style_id: u32,
        enable_interrogative_upspeak: bool,
        segment_length: Option<f64>,
    ) -> anyhow::Result<(Vec<u8>, mpsc::Receiver<anyhow::Result<Vec<u8>>>)> {
        query.validate().context("invalid AudioQuery")?;
        if segment_length.is_some_and(|length| !length.is_finite() || length * FRAME_RATE <= 0.5) {
            bail!(
                "segment_length must be finite and greater than {} seconds",
                0.5 / FRAME_RATE
            );
        }
        let permit = self.acquire_inference_slot("streaming_synthesis").await?;
        let (sender, mut receiver) = mpsc::channel(1);
        let engine = Arc::clone(&self);
        let span = tracing::Span::current();

        tokio::spawn(
            async move {
                let error_sender = sender.clone();
                let mut chunk_count = 0_u64;
                let mut audio_bytes = 0_u64;
                let mut header_delivered = false;
                let result = async {
                    let mut synthesis = engine
                        .synthesizer
                        .streaming_synthesis(&query, StyleId::new(style_id))
                        .enable_interrogative_upspeak(enable_interrogative_upspeak);
                    if let Some(segment_length) = segment_length {
                        synthesis = synthesis.segment_length(segment_length);
                    }
                    let mut stream = Box::pin(
                        synthesis
                            .perform()
                            .await
                            .context("failed to start streaming synthesis")?,
                    );
                    let header = stream
                        .next()
                        .await
                        .context("streaming synthesis did not produce a WAV header")?
                        .context("failed to produce a WAV header")?;
                    audio_bytes += header.len() as u64;
                    if sender.send(Ok(header)).await.is_err() {
                        tracing::debug!(style_id, "Streaming stopped after client disconnect");
                        return Ok::<(), anyhow::Error>(());
                    }
                    header_delivered = true;

                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk
                            .map_err(anyhow::Error::from)
                            .context("failed to produce a streaming audio chunk")?;
                        chunk_count += 1;
                        audio_bytes += chunk.len() as u64;
                        tracing::debug!(
                            style_id,
                            chunk_index = chunk_count,
                            chunk_bytes = chunk.len(),
                            audio_bytes,
                            "Streaming audio chunk produced"
                        );
                        if sender.send(Ok(chunk)).await.is_err() {
                            tracing::debug!(style_id, "Streaming stopped after client disconnect");
                            return Ok::<(), anyhow::Error>(());
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                }
                .await;

                drop(permit);
                if let Err(error) = result {
                    if header_delivered {
                        tracing::error!(style_id, %error, "Streaming synthesis failed");
                    }
                    let _ = error_sender.send(Err(error)).await;
                }
            }
            .instrument(span),
        );

        let header = receiver
            .recv()
            .await
            .context("streaming synthesis ended before producing a WAV header")??;
        Ok((header, receiver))
    }

    async fn acquire_inference_slot(
        &self,
        operation: &'static str,
    ) -> anyhow::Result<OwnedSemaphorePermit> {
        let queued_at = Instant::now();
        match Arc::clone(&self.inference_slots).try_acquire_owned() {
            Ok(permit) => Ok(permit),
            Err(_) => {
                self.queued_inferences.fetch_add(1, Ordering::Relaxed);
                let permit_result = Arc::clone(&self.inference_slots).acquire_owned().await;
                self.queued_inferences.fetch_sub(1, Ordering::Relaxed);
                let permit = permit_result.context("inference limiter is closed")?;
                let waited_ms = queued_at.elapsed().as_millis() as u64;
                if waited_ms >= 100 {
                    tracing::info!(
                        operation,
                        running_inferences = self.active_inferences(),
                        waiting_inferences = self.queued_inferences.load(Ordering::Relaxed),
                        limit = self.inference_capacity,
                        waited_ms,
                        "Inference waited for an available slot"
                    );
                }
                Ok(permit)
            }
        }
    }

    fn active_inferences(&self) -> usize {
        self.inference_capacity
            .saturating_sub(self.inference_slots.available_permits())
    }

    pub fn speakers(&self) -> &VoiceModelMeta {
        &self.speakers
    }

    pub fn supports_style(&self, style_id: u32) -> bool {
        self.speakers
            .iter()
            .flat_map(|speaker| &speaker.styles)
            .any(|style| style.id.0 == style_id)
    }

    pub fn supports_streaming_style(&self, style_id: u32) -> bool {
        self.speakers
            .iter()
            .flat_map(|speaker| &speaker.styles)
            .any(|style| style.id.0 == style_id && style.r#type == StyleType::StreamingTalk)
    }
}

fn accent_phrase_from_plan(plan: &[MoraPlan]) -> anyhow::Result<AccentPhrase> {
    anyhow::ensure!(!plan.is_empty(), "English mora plan is empty");
    let accent = [
        Stress::Primary,
        Stress::Secondary,
        Stress::Unstressed,
        Stress::Unknown,
    ]
    .into_iter()
    .find_map(|stress| {
        plan.iter()
            .position(|mora| {
                matches!(mora.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                    && mora.stress == stress
            })
            .map(|index| index + 1)
    })
    .unwrap_or(1);
    let moras = plan
        .iter()
        .map(|mora| {
            let vowel = mora.vowel.context("English mora plan lacks a CORE vowel")?;
            Ok(serde_json::json!({
                "text": mora.text,
                "consonant": mora.consonant,
                "consonant_length": mora.consonant.map(|_| 0.1_f32),
                "vowel": vowel,
                "vowel_length": 0.1_f32,
                "pitch": 0.0_f32,
            }))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let phrase: AccentPhrase = serde_json::from_value(serde_json::json!({
        "moras": moras,
        "accent": accent,
        "pause_mora": null,
        "is_interrogative": false,
    }))
    .context("English mora plan is not a valid CORE AccentPhrase")?;
    phrase
        .validate()
        .context("English mora plan failed CORE AccentPhrase validation")?;
    Ok(phrase)
}

fn voicevox_english_overrides(user_dict: &UserDict) -> HashMap<String, EnglishOverride> {
    let mut selected = HashMap::<String, (u8, EnglishOverride)>::new();
    user_dict.with_words(|words| {
        for word in words.values() {
            let surface = word.surface();
            let spans = english_spans(surface);
            if spans.len() != 1 || spans[0].start != 0 || spans[0].end != surface.len() {
                continue;
            }
            let key = normalize_english_word(surface).to_lowercase();
            let candidate = (
                word.priority().get(),
                EnglishOverride {
                    kana: word.pronunciation().to_owned(),
                    plan: None,
                },
            );
            if selected
                .get(&key)
                .is_none_or(|(priority, _)| candidate.0 > *priority)
            {
                selected.insert(key, candidate);
            }
        }
    });
    selected
        .into_iter()
        .map(|(key, (_, value))| (key, value))
        .collect()
}

fn prepare_haqumei_text(
    text: &str,
    words: &[PlannedEnglishWord],
) -> Option<(String, Vec<std::ops::Range<usize>>, usize)> {
    let mut prepared = String::with_capacity(text.len());
    let mut prepared_spans = Vec::with_capacity(words.len());
    let mut source_cursor = 0;
    let mut prepared_char_count = 0;

    for word in words {
        if !span_map_safe(&text[source_cursor..word.source_range.start])
            || word.pronunciation.kana.is_empty()
        {
            return None;
        }
        let source_segment = &text[source_cursor..word.source_range.start];
        prepared.push_str(source_segment);
        prepared_char_count += source_segment.chars().count();

        let prepared_start = prepared_char_count;
        prepared.push_str(&word.pronunciation.kana);
        prepared_char_count += word.pronunciation.kana.chars().count();
        prepared_spans.push(prepared_start..prepared_char_count);
        source_cursor = word.source_range.end;
    }
    let tail = &text[source_cursor..];
    if !span_map_safe(tail) {
        return None;
    }
    prepared.push_str(tail);
    prepared_char_count += tail.chars().count();
    Some((prepared, prepared_spans, prepared_char_count))
}

fn span_map_safe(text: &str) -> bool {
    text.chars().all(|character| {
        if character.is_control() || ('\u{ff61}'..='\u{ff9f}').contains(&character) {
            return false;
        }
        if character.is_ascii_digit() || ('\u{ff10}'..='\u{ff19}').contains(&character) {
            return false;
        }
        character.is_ascii()
            || ('\u{3000}'..='\u{30ff}').contains(&character)
            || ('\u{3400}'..='\u{4dbf}').contains(&character)
            || ('\u{4e00}'..='\u{9fff}').contains(&character)
            || ('\u{f900}'..='\u{faff}').contains(&character)
            || ('\u{ff01}'..='\u{ff60}').contains(&character)
    })
}

const ENGLISH_WORD_PAUSE_SECONDS: f32 = 0.06;

fn separates_english_words(mode: EnglishMode) -> bool {
    matches!(
        mode,
        EnglishMode::Kana
            | EnglishMode::NaturalV1
            | EnglishMode::NaturalV2
            | EnglishMode::NaturalV3
    )
}

fn adjacent_english_words_have_space(
    text: &str,
    previous: &PlannedEnglishWord,
    next: &PlannedEnglishWord,
) -> bool {
    text.get(previous.source_range.end..next.source_range.start)
        .is_some_and(|gap| !gap.is_empty() && gap.chars().all(char::is_whitespace))
}

fn apply_split_safe_english_word_pauses(
    phrases: &mut [AccentPhrase],
    words: &[PlannedEnglishWord],
    word_phrase_ranges: &[(usize, std::ops::Range<usize>)],
    text: &str,
) {
    for pair in words.windows(2) {
        let [previous, next] = pair else {
            continue;
        };
        if !adjacent_english_words_have_space(text, previous, next) {
            continue;
        }
        let Some(previous_range) = word_phrase_ranges
            .iter()
            .find_map(|(word_id, range)| (*word_id == previous.word_id).then_some(range))
        else {
            continue;
        };
        let Some(next_range) = word_phrase_ranges
            .iter()
            .find_map(|(word_id, range)| (*word_id == next.word_id).then_some(range))
        else {
            continue;
        };
        if previous_range.is_empty()
            || next_range.is_empty()
            || previous_range.end > next_range.start
        {
            continue;
        }
        let Some(phrase_index) = previous_range.end.checked_sub(1) else {
            continue;
        };
        let Some(phrase) = phrases.get_mut(phrase_index) else {
            continue;
        };
        if phrase.pause_mora.is_none() {
            phrase.pause_mora = Some(pause_mora_with_length(ENGLISH_WORD_PAUSE_SECONDS));
            tracing::debug!(
                previous_word_id = previous.word_id,
                next_word_id = next.word_id,
                pause_ms = (ENGLISH_WORD_PAUSE_SECONDS * 1000.0) as u32,
                alignment_mode = "split_safe",
                "English frontend added a brief pause between words"
            );
        }
    }
}

fn apply_english_word_pauses(
    alignment: &mut frontend::HaqumeiAlignment,
    words: &[PlannedEnglishWord],
    text: &str,
) {
    for pair in words.windows(2) {
        let [previous, next] = pair else {
            continue;
        };
        if !adjacent_english_words_have_space(text, previous, next) {
            continue;
        }
        let previous_position =
            alignment
                .mora_owners
                .iter()
                .enumerate()
                .rev()
                .find_map(|(phrase, owners)| {
                    owners
                        .iter()
                        .rposition(|owner| *owner == Some(previous.word_id))
                        .map(|mora| (phrase, mora))
                });
        let next_position =
            alignment
                .mora_owners
                .iter()
                .enumerate()
                .find_map(|(phrase, owners)| {
                    owners
                        .iter()
                        .position(|owner| *owner == Some(next.word_id))
                        .map(|mora| (phrase, mora))
                });
        let (Some((previous_phrase, previous_mora)), Some((next_phrase, next_mora))) =
            (previous_position, next_position)
        else {
            continue;
        };

        if previous_phrase == next_phrase && next_mora == previous_mora + 1 {
            if split_phrase_at_english_word_boundary(alignment, previous_phrase, next_mora) {
                tracing::debug!(
                    previous_word_id = previous.word_id,
                    next_word_id = next.word_id,
                    pause_ms = (ENGLISH_WORD_PAUSE_SECONDS * 1000.0) as u32,
                    alignment_mode = "full_context",
                    "English frontend separated adjacent words inside an accent phrase"
                );
            }
        } else if next_phrase == previous_phrase + 1
            && alignment.mora_owners[previous_phrase].len() == previous_mora + 1
            && next_mora == 0
            && alignment.phrases[previous_phrase].pause_mora.is_none()
        {
            alignment.phrases[previous_phrase].pause_mora =
                Some(pause_mora_with_length(ENGLISH_WORD_PAUSE_SECONDS));
            tracing::debug!(
                previous_word_id = previous.word_id,
                next_word_id = next.word_id,
                pause_ms = (ENGLISH_WORD_PAUSE_SECONDS * 1000.0) as u32,
                alignment_mode = "full_context",
                "English frontend added a brief pause between words"
            );
        }
    }
}

fn split_phrase_at_english_word_boundary(
    alignment: &mut frontend::HaqumeiAlignment,
    phrase_index: usize,
    split_index: usize,
) -> bool {
    let Some(phrase) = alignment.phrases.get(phrase_index) else {
        return false;
    };
    let Some(owners) = alignment.mora_owners.get(phrase_index) else {
        return false;
    };
    if split_index == 0 || split_index >= phrase.moras.len() || owners.len() != phrase.moras.len() {
        return false;
    }

    let mut right_phrase = phrase.clone();
    let original_accent = right_phrase.accent.get();
    let original_pause = right_phrase.pause_mora.clone();
    let right_moras = right_phrase.moras.split_off(split_index);
    let right_len = right_moras.len();
    if right_len == 0 {
        return false;
    }
    right_phrase.moras = right_moras;
    let right_accent = if original_accent > split_index {
        original_accent - split_index
    } else {
        right_len
    }
    .clamp(1, right_len);
    right_phrase.accent = std::num::NonZeroUsize::new(right_accent).unwrap();
    right_phrase.pause_mora = original_pause;

    let mut right_owners = alignment.mora_owners[phrase_index].clone();
    let right_owners = right_owners.split_off(split_index);
    let left = &mut alignment.phrases[phrase_index];
    left.moras.truncate(split_index);
    left.accent = std::num::NonZeroUsize::new(original_accent.min(split_index).max(1)).unwrap();
    left.pause_mora = Some(pause_mora_with_length(ENGLISH_WORD_PAUSE_SECONDS));
    left.is_interrogative = false;

    alignment.phrases.insert(phrase_index + 1, right_phrase);
    alignment.mora_owners[phrase_index].truncate(split_index);
    alignment.mora_owners.insert(phrase_index + 1, right_owners);
    true
}

fn log_english_resolution(
    word: &PlannedEnglishWord,
    surface: &str,
    mode: EnglishMode,
    alignment_mode: &'static str,
    fallback_reason: Option<&'static str>,
) {
    tracing::debug!(
        word_id = word.word_id,
        word = surface,
        source_range = %format!("{}..{}", word.source_range.start, word.source_range.end),
        pronunciation_source = word.pronunciation.source.as_str(),
        selected_moras = %word.pronunciation.kana,
        selected_rules = ?word.pronunciation.plan.as_ref().map(|plan| {
            plan.iter().map(|mora| mora.rule_id.as_str()).collect::<Vec<_>>()
        }),
        dictionary_revision = %format!("cmudict@{}", cmudict_revision()),
        variant_index = word.pronunciation.variant_index,
        ambiguous = word.pronunciation.ambiguous,
        fallback_reason,
        alignment_mode,
        english_mode = mode.as_str(),
        "English pronunciation resolved"
    );
}

fn preferred_variant(text: &str, span: &std::ops::Range<usize>) -> Option<usize> {
    if !normalize_english_word(&text[span.clone()]).eq_ignore_ascii_case("read") {
        return None;
    }
    let previous = text[..span.start]
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .next_back()?
        .to_ascii_lowercase();
    match previous.as_str() {
        "to" | "will" | "would" | "can" | "could" | "should" | "may" | "might" | "must" => Some(1),
        "have" | "has" | "had" => Some(0),
        _ => None,
    }
}

fn apply_english_corrections(
    query: &mut AudioQuery,
    corrections: &[EnglishCorrection],
    mode: EnglishMode,
) -> anyhow::Result<()> {
    if corrections.is_empty() {
        return Ok(());
    }
    let mut value = serde_json::to_value(&*query).context("failed to encode AudioQuery")?;
    let Some(phrases) = value
        .get_mut("accent_phrases")
        .and_then(serde_json::Value::as_array_mut)
    else {
        bail!("AudioQuery accent_phrases is not an array");
    };

    if mode == EnglishMode::NaturalV2 {
        let baseline = query.clone();
        apply_natural_v2_corrections(phrases, corrections);
        let decoded = serde_json::from_value::<AudioQuery>(value);
        match decoded {
            Ok(mut corrected) => {
                corrected.kana = Some(create_kana(&corrected.accent_phrases));
                if let Err(error) = corrected.validate() {
                    tracing::warn!(reason = %error, "NaturalV2 corrections were restored because the final AudioQuery was invalid");
                    *query = baseline;
                } else {
                    *query = corrected;
                }
            }
            Err(error) => {
                tracing::warn!(reason = %error, "NaturalV2 corrections were restored because the final AudioQuery could not be decoded");
                *query = baseline;
            }
        }
        return Ok(());
    }
    if mode == EnglishMode::NaturalV3 {
        let baseline = query.clone();
        apply_natural_v3_corrections(phrases, corrections);
        let decoded = serde_json::from_value::<AudioQuery>(value);
        match decoded {
            Ok(mut corrected) => {
                corrected.kana = Some(create_kana(&corrected.accent_phrases));
                if let Err(error) = corrected.validate() {
                    tracing::warn!(reason = %error, "NaturalV3 duration corrections were restored because the final AudioQuery was invalid");
                    *query = baseline;
                } else {
                    *query = corrected;
                }
            }
            Err(error) => {
                tracing::warn!(reason = %error, "NaturalV3 duration corrections were restored because the final AudioQuery could not be decoded");
                *query = baseline;
            }
        }
        return Ok(());
    }

    for correction in corrections {
        let Some(phrase) = phrases.get_mut(correction.phrase) else {
            continue;
        };
        let Some(moras) = phrase
            .get_mut("moras")
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        let Some(moras) = moras.get_mut(correction.moras.clone()) else {
            tracing::debug!(
                word_id = correction.word_id,
                source_range = %format!("{}..{}", correction.source_range.start, correction.source_range.end),
                pronunciation_source = correction.source,
                alignment_mode = correction.alignment_mode,
                "English correction skipped because mora alignment was out of bounds"
            );
            continue;
        };
        let aligned = moras.len() == correction.plan.len()
            && moras.iter().zip(&correction.plan).all(|(mora, planned)| {
                mora.get("text").and_then(serde_json::Value::as_str) == Some(planned.text.as_str())
            });
        if !aligned {
            tracing::debug!(
                word_id = correction.word_id,
                source_range = %format!("{}..{}", correction.source_range.start, correction.source_range.end),
                pronunciation_source = correction.source,
                alignment_mode = correction.alignment_mode,
                "English correction skipped because mora alignment was ambiguous"
            );
            continue;
        }

        let nucleus_id = [
            Stress::Primary,
            Stress::Secondary,
            Stress::Unstressed,
            Stress::Unknown,
        ]
        .into_iter()
        .find_map(|stress| {
            correction
                .plan
                .iter()
                .find(|mora| {
                    matches!(mora.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                        && mora.stress == stress
                })
                .and_then(|mora| mora.nucleus_id)
        });
        let nucleus = nucleus_id.and_then(|nucleus_id| {
            correction.plan.iter().position(|mora| {
                matches!(mora.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                    && mora.nucleus_id == Some(nucleus_id)
            })
        });
        let accent = correction
            .set_phrase_accent
            .then(|| nucleus.map(|nucleus| correction.moras.start + nucleus + 1))
            .flatten();

        if mode != EnglishMode::NaturalV1 {
            if let Some(accent) = accent {
                phrase["accent"] = serde_json::json!(accent);
            }
            continue;
        }

        let mut updates = Vec::with_capacity(moras.len());
        let mut valid = true;
        for (mora, planned) in moras.iter().zip(&correction.plan) {
            let Some(original_length) =
                mora.get("vowel_length").and_then(serde_json::Value::as_f64)
            else {
                valid = false;
                break;
            };
            let Some(original_pitch) = mora.get("pitch").and_then(serde_json::Value::as_f64) else {
                valid = false;
                break;
            };
            if !original_length.is_finite() || original_length <= 0.0 || !original_pitch.is_finite()
            {
                valid = false;
                break;
            }
            let (scale, floor) = match planned.role {
                MoraRole::InsertedCluster => (0.50, Some(0.025)),
                MoraRole::InsertedFinal => (0.40, Some(0.025)),
                MoraRole::InsertedOnset | MoraRole::InsertedCoda => (0.50, Some(0.025)),
                MoraRole::Nucleus | MoraRole::ReducedNucleus => match planned.stress {
                    Stress::Primary => (1.25, None),
                    Stress::Secondary => (1.10, None),
                    Stress::Unstressed => (0.85, Some(0.035)),
                    Stress::Unknown => (1.00, None),
                },
                MoraRole::GlideTail => (0.70, Some(0.035)),
                MoraRole::LengthTail => (0.85, Some(0.035)),
                MoraRole::SpecialNasal | MoraRole::SpecialClosure => (1.00, None),
            };
            let new_length = if scale == 1.0 {
                None
            } else if scale < 1.0 {
                Some(
                    (original_length * scale)
                        .max(floor.unwrap_or(0.0))
                        .min(original_length),
                )
            } else {
                Some(original_length * scale)
            };
            let vowel = mora
                .get("vowel")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let pitch_delta =
                if matches!(planned.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                    && !vowel.chars().any(char::is_uppercase)
                {
                    match planned.stress {
                        Stress::Primary => 0.10,
                        Stress::Secondary => 0.05,
                        Stress::Unstressed | Stress::Unknown => 0.0,
                    }
                } else {
                    0.0
                };
            let new_pitch = if original_pitch > 0.0 && pitch_delta != 0.0 {
                Some(original_pitch + pitch_delta)
            } else {
                None
            };
            if new_length.is_some_and(|value| !value.is_finite() || value <= 0.0)
                || new_pitch.is_some_and(|value| !value.is_finite())
            {
                valid = false;
                break;
            }
            updates.push((
                new_length.map(|value| value as f32),
                new_pitch.map(|value| value as f32),
            ));
        }
        if !valid {
            tracing::warn!(
                word_id = correction.word_id,
                source_range = %format!("{}..{}", correction.source_range.start, correction.source_range.end),
                pronunciation_source = correction.source,
                alignment_mode = correction.alignment_mode,
                "NaturalV1 kept baseline values because CORE returned invalid prosody"
            );
            continue;
        }
        for (mora, (vowel_length, pitch)) in moras.iter_mut().zip(updates) {
            if let Some(vowel_length) = vowel_length {
                mora["vowel_length"] = serde_json::json!(vowel_length);
            }
            if let Some(pitch) = pitch {
                mora["pitch"] = serde_json::json!(pitch);
            }
        }
        if let Some(accent) = accent {
            phrase["accent"] = serde_json::json!(accent);
        }
    }

    *query = serde_json::from_value(value).context("failed to decode corrected AudioQuery")?;
    query.kana = Some(create_kana(&query.accent_phrases));
    query
        .validate()
        .context("corrected AudioQuery is invalid")?;
    Ok(())
}

#[derive(Clone)]
struct NaturalV4MoraRef {
    phrase: usize,
    index: usize,
    word_id: usize,
    group_id: usize,
    syllable_id: usize,
    role: MoraRole,
    stress: Stress,
    prominence: f32,
    is_nuclear_word: bool,
    duration: f32,
}

#[cfg(test)]
fn apply_natural_v4_prosody(
    query: &mut AudioQuery,
    corrections: &[EnglishCorrection],
    sentence: &EnglishSentenceProsody,
) -> anyhow::Result<()> {
    apply_natural_sentence_prosody(query, corrections, sentence, EnglishMode::NaturalV4)
}

fn apply_natural_sentence_prosody(
    query: &mut AudioQuery,
    corrections: &[EnglishCorrection],
    sentence: &EnglishSentenceProsody,
    mode: EnglishMode,
) -> anyhow::Result<()> {
    let baseline = query.clone();
    let mut value = serde_json::to_value(&*query).context("failed to encode AudioQuery")?;
    let Some(phrases) = value
        .get_mut("accent_phrases")
        .and_then(serde_json::Value::as_array_mut)
    else {
        bail!("AudioQuery accent_phrases is not an array");
    };
    let speed_scale = query.speed_scale.get().max(0.1);
    let mut mora_refs = Vec::new();

    for correction in corrections {
        let Some(phrase) = phrases.get_mut(correction.phrase) else {
            continue;
        };
        let Some(all_moras) = phrase
            .get_mut("moras")
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        let Some(moras) = all_moras.get_mut(correction.moras.clone()) else {
            tracing::debug!(
                word_id = correction.word_id,
                "Natural sentence prosody skipped an English word whose mora range was outside its phrase"
            );
            continue;
        };
        if moras.len() != correction.plan.len()
            || moras.iter().zip(&correction.plan).any(|(mora, planned)| {
                mora.get("text").and_then(serde_json::Value::as_str) != Some(planned.text.as_str())
            })
        {
            tracing::debug!(
                word_id = correction.word_id,
                "Natural sentence prosody kept CORE output because exact English mora alignment was unavailable"
            );
            continue;
        }
        let Some(word) = sentence.words.get(correction.word_id) else {
            continue;
        };
        let original_lengths = moras
            .iter()
            .map(|mora| mora.get("vowel_length").and_then(serde_json::Value::as_f64))
            .collect::<Option<Vec<_>>>();
        let Some(original_lengths) = original_lengths.filter(|lengths| {
            lengths
                .iter()
                .all(|length| length.is_finite() && *length > 0.0)
        }) else {
            tracing::debug!(
                word_id = correction.word_id,
                "Natural sentence prosody kept CORE duration because its baseline was invalid"
            );
            continue;
        };
        let mut updated_lengths = original_lengths
            .iter()
            .map(|length| *length as f32)
            .collect::<Vec<_>>();
        let mut handled = vec![false; correction.plan.len()];
        for (index, head) in correction.plan.iter().enumerate() {
            if !matches!(head.role, MoraRole::Nucleus | MoraRole::ReducedNucleus) || handled[index]
            {
                continue;
            }
            let Some(nucleus_id) = head.nucleus_id else {
                continue;
            };
            let members = correction
                .plan
                .iter()
                .enumerate()
                .filter_map(|(member_index, member)| {
                    (member.nucleus_id == Some(nucleus_id)
                        && matches!(
                            member.role,
                            MoraRole::Nucleus
                                | MoraRole::ReducedNucleus
                                | MoraRole::GlideTail
                                | MoraRole::LengthTail
                        ))
                    .then_some(member_index)
                })
                .collect::<Vec<_>>();
            if members.is_empty() {
                continue;
            }
            let original_total = members
                .iter()
                .map(|member| updated_lengths[*member])
                .sum::<f32>();
            let has_glide = members
                .iter()
                .any(|member| correction.plan[*member].role == MoraRole::GlideTail);
            let has_length_tail = members
                .iter()
                .any(|member| correction.plan[*member].role == MoraRole::LengthTail);
            let (min_path, max_path, stress_scale) = if has_glide {
                ("duration.diphthong_min", "duration.diphthong_max", 1.0)
            } else if has_length_tail {
                ("duration.long_vowel_min", "duration.long_vowel_max", 1.0)
            } else if word.prominence <= 0.35 {
                (
                    "duration.weak_function_min",
                    "duration.weak_function_max",
                    0.85,
                )
            } else if head.role == MoraRole::ReducedNucleus {
                ("duration.reduced_min", "duration.reduced_max", 0.70)
            } else {
                match head.stress {
                    Stress::Primary
                        if sentence
                            .groups
                            .get(word.prosodic_group_id)
                            .and_then(|group| group.nuclear_accent)
                            == Some(word.id) =>
                    {
                        (
                            "duration.prominent_primary_min",
                            "duration.prominent_primary_max",
                            1.0,
                        )
                    }
                    Stress::Primary => ("duration.primary_min", "duration.primary_max", 0.95),
                    Stress::Secondary => ("duration.secondary_min", "duration.secondary_max", 0.90),
                    Stress::Unstressed | Stress::Unknown => {
                        ("duration.unstressed_min", "duration.unstressed_max", 0.80)
                    }
                }
            };
            let prominence_scale = (0.90 + 0.20 * word.prominence).clamp(0.90, 1.12);
            let min_duration = v4_f32(min_path, 0.04) / speed_scale;
            let max_duration = v4_f32(max_path, 0.08) / speed_scale;
            let target = (original_total * stress_scale * prominence_scale).clamp(
                min_duration.min(max_duration),
                max_duration.max(min_duration),
            );
            let ratios = nucleus_ratios(head.nucleus_phone.as_deref(), members.len());
            let allocation = allocate_v4_nucleus_budget(target, &ratios);
            for (member, length) in members.iter().zip(allocation) {
                updated_lengths[*member] = length;
                handled[*member] = true;
            }
        }
        for (index, planned) in correction.plan.iter().enumerate() {
            if handled[index] {
                continue;
            }
            if matches!(
                planned.role,
                MoraRole::InsertedCluster
                    | MoraRole::InsertedFinal
                    | MoraRole::InsertedOnset
                    | MoraRole::InsertedCoda
            ) {
                let min = v4_f32("duration.inserted_min", 0.025) / speed_scale;
                let max = v4_f32("duration.inserted_max", 0.045) / speed_scale;
                updated_lengths[index] = (updated_lengths[index] * 0.5).clamp(min, max);
            }
        }
        let duration_changes = correction
            .plan
            .iter()
            .enumerate()
            .filter_map(|(index, planned)| {
                let before = *original_lengths.get(index)? as f32;
                let after = *updated_lengths.get(index)?;
                (before - after)
                    .abs()
                    .gt(&0.0001)
                    .then(|| (planned.text.as_str(), before, after))
            })
            .collect::<Vec<_>>();
        for ((mora, planned), length) in moras
            .iter_mut()
            .zip(&correction.plan)
            .zip(updated_lengths.iter().copied())
        {
            mora["vowel_length"] = serde_json::json!(length);
            if planned.role == MoraRole::SpecialClosure {
                mora["pitch"] = serde_json::json!(0.0);
            }
        }
        let group = sentence.groups.get(word.prosodic_group_id);
        let is_nuclear_word = group
            .and_then(|group| group.nuclear_accent)
            .is_some_and(|nuclear| nuclear == word.id);
        for (local_index, planned) in correction.plan.iter().enumerate() {
            let syllable = word
                .syllables
                .iter()
                .find(|syllable| syllable.id == planned.syllable_id);
            mora_refs.push(NaturalV4MoraRef {
                phrase: correction.phrase,
                index: correction.moras.start + local_index,
                word_id: word.id,
                group_id: word.prosodic_group_id,
                syllable_id: planned.syllable_id,
                role: planned.role,
                stress: syllable.map_or(planned.stress, |syllable| syllable.lexical_stress),
                prominence: syllable.map_or(0.0, |syllable| syllable.prominence),
                is_nuclear_word,
                duration: updated_lengths[local_index]
                    + moras
                        .get(local_index)
                        .and_then(|mora| mora.get("consonant_length"))
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0) as f32,
            });
        }
        tracing::debug!(
            word_id = correction.word_id,
            source_range = %format!("{}..{}", correction.source_range.start, correction.source_range.end),
            alignment_mode = correction.alignment_mode,
            duration_changes = ?duration_changes,
            "Natural sentence prosody applied CORE-relative English duration corrections"
        );
    }

    // A CORE AccentPhrase can contain several lexical words; select only its strongest
    // eligible English nucleus as the Japanese accent anchor.
    let mut phrase_accents = HashMap::<usize, (f32, usize)>::new();
    for reference in &mora_refs {
        if !matches!(reference.role, MoraRole::Nucleus | MoraRole::ReducedNucleus) {
            continue;
        }
        let score = reference.prominence + if reference.is_nuclear_word { 0.15 } else { 0.0 };
        if phrase_accents
            .get(&reference.phrase)
            .is_none_or(|(current, _)| score > *current)
        {
            phrase_accents.insert(reference.phrase, (score, reference.index + 1));
        }
    }
    for (phrase_index, (_, accent)) in phrase_accents {
        if let Some(phrase) = phrases.get_mut(phrase_index) {
            phrase["accent"] = serde_json::json!(accent);
        }
    }

    match mode {
        EnglishMode::NaturalV4 => {
            apply_natural_v4_pitch(&baseline, &mut value, &mora_refs, sentence)?;
        }
        EnglishMode::NaturalV5 => {
            apply_natural_v5_pitch(&baseline, &mut value, &mora_refs, sentence)?;
        }
        _ => bail!("natural sentence prosody requires natural_v4 or natural_v5"),
    }
    match serde_json::from_value::<AudioQuery>(value) {
        Ok(mut corrected) => {
            corrected.kana = Some(create_kana(&corrected.accent_phrases));
            if let Err(error) = corrected.validate() {
                tracing::warn!(mode = mode.as_str(), reason = %error, "Natural prosody was restored because the final AudioQuery was invalid");
                *query = baseline;
            } else {
                *query = corrected;
            }
        }
        Err(error) => {
            tracing::warn!(mode = mode.as_str(), reason = %error, "Natural prosody was restored because the final AudioQuery could not be decoded");
            *query = baseline;
        }
    }
    Ok(())
}

fn allocate_v4_nucleus_budget(target: f32, ratios: &[f32]) -> Vec<f32> {
    if ratios.is_empty() {
        return Vec::new();
    }
    let floor = 0.025;
    let target = target.max(floor * ratios.len() as f32);
    let weights = ratios
        .iter()
        .map(|ratio| ratio.max(0.0001))
        .collect::<Vec<_>>();
    let mut result = vec![0.0; weights.len()];
    let mut active = (0..weights.len()).collect::<Vec<_>>();
    let mut remaining = target;
    while !active.is_empty() {
        let total = active.iter().map(|index| weights[*index]).sum::<f32>();
        let under_floor = active
            .iter()
            .copied()
            .filter(|index| remaining * weights[*index] / total < floor)
            .collect::<Vec<_>>();
        if under_floor.is_empty() {
            for index in active {
                result[index] = remaining * weights[index] / total;
            }
            break;
        }
        for index in &under_floor {
            result[*index] = floor;
            remaining -= floor;
        }
        active.retain(|index| !under_floor.contains(index));
    }
    result
}

fn apply_natural_v4_pitch(
    baseline: &AudioQuery,
    value: &mut serde_json::Value,
    mora_refs: &[NaturalV4MoraRef],
    sentence: &EnglishSentenceProsody,
) -> anyhow::Result<()> {
    let Some(phrases) = value
        .get_mut("accent_phrases")
        .and_then(serde_json::Value::as_array_mut)
    else {
        bail!("AudioQuery accent_phrases is not an array");
    };
    let baseline_pitches = baseline
        .accent_phrases
        .iter()
        .flat_map(|phrase| phrase.moras.iter())
        .map(|mora| mora.pitch.get())
        .filter(|pitch| pitch.is_finite() && *pitch > 0.0)
        .collect::<Vec<_>>();
    if baseline_pitches.is_empty() {
        return Ok(());
    }
    let mut sorted = baseline_pitches.clone();
    sorted.sort_by(f32::total_cmp);
    let base = sorted[sorted.len() / 2];
    let speaker_min = sorted[0] - 0.35;
    let speaker_max = sorted[sorted.len() - 1] + 0.35;
    let mut time_centers = HashMap::<(usize, usize), f32>::new();

    for (group_id, group) in sentence.groups.iter().enumerate() {
        let group_refs = mora_refs
            .iter()
            .filter(|reference| reference.group_id == group_id)
            .collect::<Vec<_>>();
        if group_refs.is_empty() {
            continue;
        }
        let total = group_refs
            .iter()
            .map(|reference| reference.duration)
            .sum::<f32>()
            .max(0.001);
        let mut cursor = 0.0_f32;
        for reference in &group_refs {
            time_centers.insert(
                (reference.phrase, reference.index),
                cursor + reference.duration * 0.5,
            );
            cursor += reference.duration;
        }
        let mut events = Vec::<(usize, usize, f32, f32)>::new();
        for reference in &group_refs {
            if !matches!(reference.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                || !matches!(reference.stress, Stress::Primary | Stress::Secondary)
                || reference.prominence <= 0.0
                || events.iter().any(|(word_id, syllable_id, _, _)| {
                    *word_id == reference.word_id && *syllable_id == reference.syllable_id
                })
            {
                continue;
            }
            if let Some(center) = time_centers.get(&(reference.phrase, reference.index)) {
                let base_amplitude = if reference.is_nuclear_word {
                    v4_f32("pitch.nuclear_amplitude", 0.24)
                } else {
                    v4_f32("pitch.prenuclear_amplitude", 0.12)
                };
                events.push((
                    reference.word_id,
                    reference.syllable_id,
                    *center,
                    base_amplitude * reference.prominence.min(1.0),
                ));
            }
        }
        let sigma = v4_f32("pitch.event_sigma_seconds", 0.10).max(0.01);
        let amplitude_cap = v4_f32("pitch.max_combined_amplitude", 0.30);
        let boundary_delta = v4_boundary_tone(group);
        let mut pitch_points = Vec::<(usize, f32, f32, f32)>::new();
        for reference in &group_refs {
            let Some(center) = time_centers
                .get(&(reference.phrase, reference.index))
                .copied()
            else {
                continue;
            };
            let mut event_value = events
                .iter()
                .map(|(_, _, event_center, amplitude)| {
                    let z = (center - event_center) / sigma;
                    amplitude * (-0.5 * z * z).exp()
                })
                .sum::<f32>()
                .clamp(-amplitude_cap, amplitude_cap);
            if !event_value.is_finite() {
                event_value = 0.0;
            }
            let normalized_time = (center / total).clamp(0.0, 1.0);
            let boundary_progress = ((normalized_time - 0.70) / 0.30).clamp(0.0, 1.0);
            let boundary_ramp =
                boundary_progress * boundary_progress * (3.0 - 2.0 * boundary_progress);
            let declination = -v4_f32("pitch.declination", 0.14) * normalized_time;
            let target = (base + declination + event_value + boundary_delta * boundary_ramp)
                .clamp(speaker_min, speaker_max);
            let Some(mora) = phrases
                .get_mut(reference.phrase)
                .and_then(|phrase| phrase.get_mut("moras"))
                .and_then(serde_json::Value::as_array_mut)
                .and_then(|moras| moras.get_mut(reference.index))
            else {
                continue;
            };
            let Some(original) = mora.get("pitch").and_then(serde_json::Value::as_f64) else {
                continue;
            };
            if original <= 0.0 {
                mora["pitch"] = serde_json::json!(0.0);
                pitch_points.push((reference.index, 0.0, target, 0.0));
                continue;
            }
            let alpha = v4_f32("pitch.blend", 0.80);
            let max_delta = v4_f32("pitch.max_delta", 0.35);
            let delta = ((target - original as f32) * alpha).clamp(-max_delta, max_delta);
            let final_pitch = (original as f32 + delta).clamp(speaker_min, speaker_max);
            mora["pitch"] = serde_json::json!(final_pitch);
            pitch_points.push((reference.index, original as f32, target, final_pitch));
        }
        tracing::debug!(
            group_id,
            boundary = ?group.boundary,
            contour = ?group.contour,
            speaker_base = base,
            core_target_final = ?pitch_points,
            "NaturalV4 generated and blended a phrase-level pitch curve"
        );
    }

    // Limit abrupt jumps across voiced English moras. Zero-pitch morae are skipped and
    // therefore never become a smoothing value for the following voiced mora.
    let mut previous: Option<(f32, usize)> = None;
    let max_change = v4_f32("pitch.max_adjacent_change", 0.30);
    for reference in mora_refs {
        let Some(mora) = phrases
            .get_mut(reference.phrase)
            .and_then(|phrase| phrase.get_mut("moras"))
            .and_then(serde_json::Value::as_array_mut)
            .and_then(|moras| moras.get_mut(reference.index))
        else {
            continue;
        };
        let Some(current) = mora.get("pitch").and_then(serde_json::Value::as_f64) else {
            continue;
        };
        if current <= 0.0 {
            continue;
        }
        if let Some((previous_pitch, previous_group)) = previous {
            if reference.group_id == previous_group {
                let smoothed = (current as f32)
                    .clamp(previous_pitch - max_change, previous_pitch + max_change);
                mora["pitch"] = serde_json::json!(smoothed);
                previous = Some((smoothed, reference.group_id));
                continue;
            }
        }
        previous = Some((current as f32, reference.group_id));
    }
    Ok(())
}

#[derive(Clone)]
struct NaturalV5PitchPoint {
    reference: NaturalV4MoraRef,
    time: f32,
    original: f32,
    baseline: f32,
    residual: f32,
    gain: f32,
    accent_event: f32,
    boundary_event: f32,
    continuity_anchor: Option<f32>,
}

#[derive(Clone)]
struct NaturalV5Syllable {
    word_id: usize,
    syllable_id: usize,
    center: f32,
    duration: f32,
    original_pitch: f32,
    baseline_pitch: f32,
    stress: Stress,
    reduced: bool,
    prominence: f32,
    is_nuclear_word: bool,
    point_indices: Vec<usize>,
}

#[derive(Clone, Copy, Debug)]
enum NaturalV5EventKind {
    Weak,
    Prenuclear,
    Strong,
    Nuclear,
    Contrastive,
}

#[derive(Clone, Copy)]
struct NaturalV5Event {
    center: f32,
    rise_sigma: f32,
    fall_sigma: f32,
    amplitude: f32,
    kind: NaturalV5EventKind,
}

fn apply_natural_v5_pitch(
    baseline_query: &AudioQuery,
    value: &mut serde_json::Value,
    mora_refs: &[NaturalV4MoraRef],
    sentence: &EnglishSentenceProsody,
) -> anyhow::Result<()> {
    let Some(phrases) = value
        .get_mut("accent_phrases")
        .and_then(serde_json::Value::as_array_mut)
    else {
        bail!("AudioQuery accent_phrases is not an array");
    };
    let mut points = Vec::<NaturalV5PitchPoint>::new();
    let mut range_fallback_groups = Vec::<usize>::new();
    let sigma = v5_f32("pitch.baseline_sigma_seconds", 0.35).max(0.01);

    for (group_id, group) in sentence.groups.iter().enumerate() {
        let mut group_refs = mora_refs
            .iter()
            .filter(|reference| reference.group_id == group_id)
            .cloned()
            .collect::<Vec<_>>();
        group_refs.sort_by_key(|reference| (reference.phrase, reference.index));
        if group_refs.is_empty() {
            continue;
        }
        let group_start = points.len();
        let mut cursor = 0.0_f32;
        for reference in group_refs {
            let duration = reference.duration.max(0.001);
            let original = baseline_query
                .accent_phrases
                .get(reference.phrase)
                .and_then(|phrase| phrase.moras.get(reference.index))
                .map(|mora| mora.pitch.get())
                .filter(|pitch| pitch.is_finite() && *pitch > 0.0)
                .unwrap_or(0.0);
            points.push(NaturalV5PitchPoint {
                reference,
                time: cursor + duration * 0.5,
                original,
                baseline: 0.0,
                residual: 0.0,
                gain: 1.0,
                accent_event: 0.0,
                boundary_event: 0.0,
                continuity_anchor: None,
            });
            cursor += duration;
        }
        let group_end = points.len();
        let voiced = (group_start..group_end)
            .filter(|index| points[*index].original > 0.0)
            .collect::<Vec<_>>();
        if voiced.is_empty() {
            continue;
        }

        // Gaussian smoothing only sees voiced CORE values from this prosodic group.
        for index in &voiced {
            let time = points[*index].time;
            let (weighted_pitch, total_weight) = voiced
                .iter()
                .map(|other| {
                    let distance = (time - points[*other].time) / sigma;
                    let duration_weight = points[*other].reference.duration.max(0.001);
                    let weight = (-0.5 * distance * distance).exp() * duration_weight;
                    (points[*other].original * weight, weight)
                })
                .fold((0.0, 0.0), |(pitch_sum, weight_sum), (pitch, weight)| {
                    (pitch_sum + pitch, weight_sum + weight)
                });
            let smoothed = if total_weight > 0.0 {
                weighted_pitch / total_weight
            } else {
                points[*index].original
            };
            points[*index].baseline = smoothed;
            points[*index].residual = points[*index].original - smoothed;
        }

        let mut syllables = Vec::<NaturalV5Syllable>::new();
        for index in group_start..group_end {
            let point = &points[index];
            if point.original <= 0.0
                || !matches!(
                    point.reference.role,
                    MoraRole::Nucleus
                        | MoraRole::ReducedNucleus
                        | MoraRole::GlideTail
                        | MoraRole::LengthTail
                )
            {
                continue;
            }
            if let Some(syllable) = syllables.iter_mut().find(|syllable| {
                syllable.word_id == point.reference.word_id
                    && syllable.syllable_id == point.reference.syllable_id
            }) {
                let duration = point.reference.duration.max(0.001);
                syllable.center = (syllable.center * syllable.duration + point.time * duration)
                    / (syllable.duration + duration);
                syllable.original_pitch = (syllable.original_pitch * syllable.duration
                    + point.original * duration)
                    / (syllable.duration + duration);
                syllable.baseline_pitch = (syllable.baseline_pitch * syllable.duration
                    + point.baseline * duration)
                    / (syllable.duration + duration);
                syllable.duration += duration;
                syllable.point_indices.push(index);
                syllable.reduced |= point.reference.role == MoraRole::ReducedNucleus;
            } else {
                syllables.push(NaturalV5Syllable {
                    word_id: point.reference.word_id,
                    syllable_id: point.reference.syllable_id,
                    center: point.time,
                    duration: point.reference.duration.max(0.001),
                    original_pitch: point.original,
                    baseline_pitch: point.baseline,
                    stress: point.reference.stress,
                    reduced: point.reference.role == MoraRole::ReducedNucleus,
                    prominence: point.reference.prominence,
                    is_nuclear_word: point.reference.is_nuclear_word,
                    point_indices: vec![index],
                });
            }
        }
        syllables.sort_by(|left, right| left.center.total_cmp(&right.center));

        // A nucleus and its length or diphthong tail share one gain. Inserted vowels
        // keep their own lower gain and never become event centers.
        let mut syllable_gains = HashMap::<(usize, usize), f32>::new();
        for syllable in &syllables {
            let Some(word) = sentence.words.get(syllable.word_id) else {
                continue;
            };
            let gain = natural_v5_syllable_gain(syllable, word);
            syllable_gains.insert((syllable.word_id, syllable.syllable_id), gain);
            for index in &syllable.point_indices {
                points[*index].gain = gain;
            }
        }
        for index in group_start..group_end {
            if points[index].original <= 0.0 {
                continue;
            }
            if is_inserted_vowel(points[index].reference.role) {
                points[index].gain = v5_f32("gain.inserted_vowel", 0.40);
            } else if points[index].reference.role == MoraRole::SpecialNasal {
                points[index].gain = syllable_gains
                    .get(&(
                        points[index].reference.word_id,
                        points[index].reference.syllable_id,
                    ))
                    .copied()
                    .unwrap_or(v5_f32("gain.secondary", 0.95));
            } else if !is_nucleus_member(points[index].reference.role) {
                let word = sentence.words.get(points[index].reference.word_id);
                points[index].gain = word
                    .filter(|word| !is_content_word(word.pos))
                    .map_or(v5_f32("gain.secondary", 0.95), |_| {
                        v5_f32("gain.function_word", 0.60)
                    });
            }
        }

        let events = natural_v5_accent_events(&syllables, sentence, group);
        for point_index in group_start..group_end {
            if points[point_index].original <= 0.0 {
                continue;
            }
            let time = points[point_index].time;
            points[point_index].accent_event = events
                .iter()
                .map(|event| natural_v5_asymmetric_event(time, event))
                .sum::<f32>()
                .clamp(
                    -v5_f32("pitch.max_combined_event_amplitude", 0.45),
                    v5_f32("pitch.max_combined_event_amplitude", 0.45),
                );
        }

        let boundary = natural_v5_boundary_amplitude(group_id, sentence, group);
        if boundary != 0.0
            && let Some(last) = syllables.last()
        {
            let existing_delta = syllables
                .iter()
                .rev()
                .nth(1)
                .map(|previous| last.original_pitch - previous.original_pitch)
                .unwrap_or(0.0);
            let additional = if boundary < 0.0 {
                -((-boundary - (-existing_delta).max(0.0)).max(0.0))
            } else {
                (boundary - existing_delta.max(0.0)).max(0.0)
            };
            let event = NaturalV5Event {
                center: last.center,
                rise_sigma: if additional < 0.0 {
                    v5_f32("event.strong.rise_sigma", 0.07)
                } else {
                    v5_f32("event.strong.rise_sigma", 0.09)
                },
                fall_sigma: v5_f32("event.strong.fall_sigma", 0.14),
                amplitude: additional,
                kind: NaturalV5EventKind::Strong,
            };
            for point_index in group_start..group_end {
                if points[point_index].original > 0.0 {
                    points[point_index].boundary_event =
                        natural_v5_asymmetric_event(points[point_index].time, &event);
                }
            }
        }

        for inserted_index in group_start..group_end {
            let inserted = &points[inserted_index];
            if inserted.original <= 0.0 || !is_inserted_vowel(inserted.reference.role) {
                continue;
            }
            let anchor = (group_start..group_end)
                .filter(|index| {
                    points[*index].original > 0.0
                        && points[*index].reference.word_id == inserted.reference.word_id
                        && points[*index].reference.syllable_id == inserted.reference.syllable_id
                        && is_nucleus_member(points[*index].reference.role)
                })
                .map(|index| {
                    let duration = points[index].reference.duration.max(0.001);
                    (
                        natural_v5_candidate_pitch(&points[index], 1.0) * duration,
                        duration,
                    )
                })
                .fold((0.0, 0.0), |(pitch, weight), (weighted, next_weight)| {
                    (pitch + weighted, weight + next_weight)
                });
            if anchor.1 > 0.0 {
                points[inserted_index].continuity_anchor = Some(anchor.0 / anchor.1);
            }
        }

        let original_group = voiced
            .iter()
            .map(|index| points[*index].original)
            .collect::<Vec<_>>();
        let original_range = quantile_range(&original_group);
        let mut group_candidates = (group_start..group_end)
            .filter(|index| points[*index].original > 0.0)
            .map(|index| natural_v5_candidate_pitch(&points[index], 1.0))
            .collect::<Vec<_>>();
        let mut candidate_range = quantile_range(&group_candidates);
        if voiced.len() >= 5 && original_range > 0.025 {
            let min_ratio = v5_f32("range.min_ratio", 0.90);
            let max_ratio = v5_f32("range.max_ratio", 1.50);
            if candidate_range / original_range < min_ratio && candidate_range > 0.0001 {
                let target_ratio = v5_f32("range.target_ratio", 1.15);
                let scale = (target_ratio * original_range / candidate_range).clamp(1.0, 1.5);
                for index in group_start..group_end {
                    let point = &points[index];
                    let Some(word) = sentence.words.get(point.reference.word_id) else {
                        continue;
                    };
                    if point.original > 0.0
                        && is_content_word(word.pos)
                        && is_nucleus_member(point.reference.role)
                    {
                        points[index].gain *= scale;
                    }
                }
                group_candidates = (group_start..group_end)
                    .filter(|index| points[*index].original > 0.0)
                    .map(|index| natural_v5_candidate_pitch(&points[index], 1.0))
                    .collect();
                candidate_range = quantile_range(&group_candidates);
            }
            let adjusted_ratio = candidate_range / original_range;
            if adjusted_ratio > max_ratio {
                let event_scale = max_ratio / adjusted_ratio;
                for index in group_start..group_end {
                    points[index].accent_event *= event_scale;
                    points[index].boundary_event *= event_scale;
                }
                group_candidates = (group_start..group_end)
                    .filter(|index| points[*index].original > 0.0)
                    .map(|index| natural_v5_candidate_pitch(&points[index], 1.0))
                    .collect();
                candidate_range = quantile_range(&group_candidates);
            }
        } else {
            range_fallback_groups.push(group_id);
        }
        let final_range = quantile_range(&group_candidates);
        let ratio = if original_range > 0.025 {
            final_range / original_range
        } else {
            1.0
        };
        tracing::debug!(
            group_id,
            boundary = ?group.boundary,
            contour = ?group.contour,
            strong_boundary = group.strong_boundary,
            voiced_mora_count = voiced.len(),
            core_range = original_range,
            corrected_range = final_range,
            range_ratio = ratio,
            events = ?events.iter().map(|event| (event.kind, event.center, event.amplitude)).collect::<Vec<_>>(),
            curve = ?(group_start..group_end).map(|index| {
                let point = &points[index];
                (point.reference.word_id, point.reference.syllable_id, point.original, point.baseline, point.residual, point.gain, point.accent_event, point.boundary_event)
            }).collect::<Vec<_>>(),
            "NaturalV5 preserved CORE pitch residuals and applied sparse prosody"
        );
    }

    if !range_fallback_groups.is_empty() {
        // Very short or nearly level phrases borrow the speaker-wide range as a
        // sanity check; only their content-word nuclei can receive extra gain.
        let speaker_original = baseline_query
            .accent_phrases
            .iter()
            .flat_map(|phrase| phrase.moras.iter())
            .map(|mora| mora.pitch.get())
            .filter(|pitch| pitch.is_finite() && *pitch > 0.0)
            .collect::<Vec<_>>();
        let english_pitch_by_mora = points
            .iter()
            .map(|point| {
                (
                    (point.reference.phrase, point.reference.index),
                    natural_v5_candidate_pitch(point, 1.0),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut speaker_candidates = Vec::new();
        for (phrase_id, phrase) in baseline_query.accent_phrases.iter().enumerate() {
            for (mora_id, mora) in phrase.moras.iter().enumerate() {
                let original = mora.pitch.get();
                if original.is_finite() && original > 0.0 {
                    speaker_candidates.push(
                        english_pitch_by_mora
                            .get(&(phrase_id, mora_id))
                            .copied()
                            .unwrap_or(original),
                    );
                }
            }
        }
        let before_range = quantile_range(&speaker_original);
        let after_range = quantile_range(&speaker_candidates);
        let ratio = if before_range > 0.025 {
            after_range / before_range
        } else {
            1.0
        };
        if speaker_original.len() >= 5
            && before_range > 0.025
            && ratio < v5_f32("range.min_ratio", 0.90)
            && after_range > 0.0001
        {
            let scale =
                (v5_f32("range.target_ratio", 1.15) * before_range / after_range).clamp(1.0, 1.5);
            for point in &mut points {
                if range_fallback_groups.contains(&point.reference.group_id)
                    && point.original > 0.0
                    && is_nucleus_member(point.reference.role)
                    && sentence
                        .words
                        .get(point.reference.word_id)
                        .is_some_and(|word| is_content_word(word.pos))
                {
                    point.gain *= scale;
                }
            }
        }
        let adjusted_pitch_by_mora = points
            .iter()
            .map(|point| {
                (
                    (point.reference.phrase, point.reference.index),
                    natural_v5_candidate_pitch(point, 1.0),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut adjusted_speaker_candidates = Vec::new();
        for (phrase_id, phrase) in baseline_query.accent_phrases.iter().enumerate() {
            for (mora_id, mora) in phrase.moras.iter().enumerate() {
                let original = mora.pitch.get();
                if original.is_finite() && original > 0.0 {
                    adjusted_speaker_candidates.push(
                        adjusted_pitch_by_mora
                            .get(&(phrase_id, mora_id))
                            .copied()
                            .unwrap_or(original),
                    );
                }
            }
        }
        let adjusted_range = quantile_range(&adjusted_speaker_candidates);
        let adjusted_ratio = if before_range > 0.025 {
            adjusted_range / before_range
        } else {
            1.0
        };
        tracing::debug!(
            fallback_group_count = range_fallback_groups.len(),
            speaker_core_range = before_range,
            speaker_corrected_range = adjusted_range,
            speaker_range_ratio = adjusted_ratio,
            "NaturalV5 used speaker-wide pitch range for short prosodic groups"
        );
    }

    let max_delta = v5_f32("pitch.max_pitch_delta", 0.40);
    let mut final_voice = Vec::new();
    let mut content_voice = Vec::new();
    let mut function_voice = Vec::new();
    let mut syllable_totals = HashMap::<(usize, usize, usize), (f32, f32, f32, Stress)>::new();
    for point in &points {
        let Some(mora) = phrases
            .get_mut(point.reference.phrase)
            .and_then(|phrase| phrase.get_mut("moras"))
            .and_then(serde_json::Value::as_array_mut)
            .and_then(|moras| moras.get_mut(point.reference.index))
        else {
            continue;
        };
        if point.original <= 0.0 {
            mora["pitch"] = serde_json::json!(0.0);
            continue;
        }
        let corrected = natural_v5_candidate_pitch(&point, 1.0);
        let delta = (corrected - point.original).clamp(-max_delta, max_delta);
        let final_pitch = (point.original + delta).max(f32::MIN_POSITIVE);
        mora["pitch"] = serde_json::json!(final_pitch);
        final_voice.push(final_pitch);
        if is_nucleus_member(point.reference.role) {
            let duration = point.reference.duration.max(0.001);
            let word = sentence.words.get(point.reference.word_id);
            if word.is_some_and(|word| is_content_word(word.pos)) {
                content_voice.push(final_pitch);
            } else {
                function_voice.push(final_pitch);
            }
            let entry = syllable_totals
                .entry((
                    point.reference.group_id,
                    point.reference.word_id,
                    point.reference.syllable_id,
                ))
                .or_insert((0.0, 0.0, 0.0, point.reference.stress));
            entry.0 += final_pitch * duration;
            entry.1 += duration;
            entry.2 += point.time * duration;
        }
    }
    let mut syllable_summary = syllable_totals
        .into_iter()
        .filter_map(
            |((group_id, word_id, syllable_id), (pitch_sum, duration, time_sum, stress))| {
                (duration > 0.0).then_some((
                    group_id,
                    word_id,
                    syllable_id,
                    time_sum / duration,
                    pitch_sum / duration,
                    stress,
                ))
            },
        )
        .collect::<Vec<_>>();
    syllable_summary.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.3.total_cmp(&right.3))
    });
    let mut stressed_neighbor_deltas = Vec::new();
    let mut phrase_boundary_deltas = Vec::new();
    for (index, syllable) in syllable_summary.iter().enumerate() {
        if matches!(syllable.5, Stress::Primary | Stress::Secondary) {
            let previous = index.checked_sub(1).and_then(|candidate| {
                (syllable_summary[candidate].0 == syllable.0)
                    .then_some(syllable_summary[candidate].4)
            });
            let next = syllable_summary
                .get(index + 1)
                .and_then(|candidate| (candidate.0 == syllable.0).then_some(candidate.4));
            if let Some(neighbor) = match (previous, next) {
                (Some(left), Some(right)) => Some((left + right) * 0.5),
                (Some(value), None) | (None, Some(value)) => Some(value),
                (None, None) => None,
            } {
                stressed_neighbor_deltas.push((syllable.4 - neighbor).abs());
            }
        }
    }
    for pair in syllable_summary.windows(2) {
        if pair[0].0 != pair[1].0 {
            phrase_boundary_deltas.push(pair[1].4 - pair[0].4);
        }
    }
    tracing::debug!(
        voiced_mora_count = final_voice.len(),
        voiced_pitch_stddev = pitch_stddev(&final_voice),
        voiced_pitch_q90_q10 = quantile_range(&final_voice),
        stressed_neighbor_delta = mean_value(&stressed_neighbor_deltas),
        function_pitch_stddev = pitch_stddev(&function_voice),
        content_pitch_stddev = pitch_stddev(&content_voice),
        function_pitch_q90_q10 = quantile_range(&function_voice),
        content_pitch_q90_q10 = quantile_range(&content_voice),
        phrase_boundary_delta = mean_value(&phrase_boundary_deltas),
        "NaturalV5 pitch evaluation metrics"
    );
    Ok(())
}

fn natural_v5_syllable_gain(syllable: &NaturalV5Syllable, word: &EnglishWordProsody) -> f32 {
    if !is_content_word(word.pos) {
        return v5_f32("gain.function_word", 0.60);
    }
    if syllable.is_nuclear_word && syllable.stress == Stress::Primary {
        return v5_f32("gain.nuclear", 1.40);
    }
    if syllable.reduced {
        return v5_f32("gain.reduced", 0.65);
    }
    if syllable.stress == Stress::Primary && word.prominence >= 0.80 {
        return v5_f32("gain.prominent", 1.20);
    }
    match syllable.stress {
        Stress::Primary => v5_f32("gain.primary", 1.05),
        Stress::Secondary => v5_f32("gain.secondary", 0.95),
        Stress::Unstressed | Stress::Unknown => v5_f32("gain.unstressed", 0.80),
    }
}

fn natural_v5_accent_events(
    syllables: &[NaturalV5Syllable],
    sentence: &EnglishSentenceProsody,
    group: &ProsodicGroup,
) -> Vec<NaturalV5Event> {
    let primary = |syllable: &&NaturalV5Syllable| syllable.stress == Stress::Primary;
    let nuclear_word = group.nuclear_accent;
    let contrastive = syllables
        .iter()
        .filter(|syllable| {
            sentence
                .words
                .get(syllable.word_id)
                .is_some_and(|word| word.contrastive)
                && (syllable.stress == Stress::Primary || syllable.stress == Stress::Secondary)
        })
        .max_by(|left, right| left.prominence.total_cmp(&right.prominence));
    let nuclear = syllables
        .iter()
        .filter(|syllable| {
            Some(syllable.word_id) == nuclear_word
                && (syllable.stress == Stress::Primary || syllable.stress == Stress::Secondary)
        })
        .max_by(|left, right| left.prominence.total_cmp(&right.prominence));
    let prenuclear = syllables
        .iter()
        .filter(|syllable| {
            Some(syllable.word_id) != nuclear_word
                && primary(syllable)
                && sentence
                    .words
                    .get(syllable.word_id)
                    .is_some_and(|word| is_content_word(word.pos))
        })
        .max_by(|left, right| left.prominence.total_cmp(&right.prominence));
    let weak = syllables
        .iter()
        .filter(|syllable| {
            syllable.stress == Stress::Secondary
                && sentence
                    .words
                    .get(syllable.word_id)
                    .is_some_and(|word| is_content_word(word.pos))
        })
        .max_by(|left, right| left.prominence.total_cmp(&right.prominence));

    let mut selected = Vec::<(&NaturalV5Syllable, NaturalV5EventKind)>::new();
    if let Some(candidate) = contrastive {
        selected.push((candidate, NaturalV5EventKind::Contrastive));
    }
    if let Some(candidate) = nuclear
        && !selected.iter().any(|(existing, _)| {
            existing.word_id == candidate.word_id && existing.syllable_id == candidate.syllable_id
        })
    {
        selected.push((candidate, NaturalV5EventKind::Nuclear));
    }
    if let Some(candidate) = prenuclear
        && !selected.iter().any(|(existing, _)| {
            existing.word_id == candidate.word_id && existing.syllable_id == candidate.syllable_id
        })
    {
        let kind = sentence
            .words
            .get(candidate.word_id)
            .is_some_and(|word| word.prominence >= 0.90)
            .then_some(NaturalV5EventKind::Strong)
            .unwrap_or(NaturalV5EventKind::Prenuclear);
        selected.push((candidate, kind));
    }
    if selected.len() < 3
        && let Some(candidate) = weak
        && !selected.iter().any(|(existing, _)| {
            existing.word_id == candidate.word_id && existing.syllable_id == candidate.syllable_id
        })
    {
        selected.push((candidate, NaturalV5EventKind::Weak));
    }

    let interval = v5_f32("pitch.min_event_interval_seconds", 0.20).max(0.01);
    let mut events = Vec::<NaturalV5Event>::new();
    for (syllable, kind) in selected {
        let (path, fallback) = match kind {
            NaturalV5EventKind::Weak => ("event.weak", 0.08),
            NaturalV5EventKind::Prenuclear => ("event.prenuclear", 0.15),
            NaturalV5EventKind::Strong => ("event.strong", 0.22),
            NaturalV5EventKind::Nuclear => ("event.nuclear", 0.32),
            NaturalV5EventKind::Contrastive => ("event.contrastive", 0.36),
        };
        let mut desired = v5_f32(&format!("{path}.amplitude"), fallback)
            * (0.65
                + 0.35
                    * sentence
                        .words
                        .get(syllable.word_id)
                        .map_or(0.0, |word| word.prominence.clamp(0.0, 1.0)));
        if let Some(distance) = events
            .iter()
            .map(|event| (syllable.center - event.center).abs())
            .min_by(f32::total_cmp)
            .filter(|distance| *distance < interval)
        {
            desired *= (distance / interval).clamp(0.20, 1.0);
        }
        let existing_prominence = syllable.original_pitch - syllable.baseline_pitch;
        let amplitude = (desired - existing_prominence).clamp(0.0, desired);
        if amplitude <= 0.0001 {
            continue;
        }
        events.push(NaturalV5Event {
            center: syllable.center,
            rise_sigma: v5_f32(&format!("{path}.rise_sigma"), 0.09).max(0.01),
            fall_sigma: v5_f32(&format!("{path}.fall_sigma"), 0.16).max(0.01),
            amplitude,
            kind,
        });
    }
    events
}

fn natural_v5_boundary_amplitude(
    group_id: usize,
    sentence: &EnglishSentenceProsody,
    group: &ProsodicGroup,
) -> f32 {
    let final_group = group_id + 1 == sentence.groups.len();
    match group.boundary {
        BoundaryKind::None if final_group => -v5_f32("boundary.falling", 0.22),
        BoundaryKind::None | BoundaryKind::Minor => 0.0,
        BoundaryKind::Comma | BoundaryKind::Clause => v5_f32("boundary.continuing", 0.12),
        BoundaryKind::Sentence if group.contour == ContourKind::Rising => {
            if group.strong_boundary {
                v5_f32("boundary.strong_rising", 0.35)
            } else {
                v5_f32("boundary.rising", 0.25)
            }
        }
        BoundaryKind::Sentence if group.strong_boundary => -v5_f32("boundary.strong_falling", 0.30),
        BoundaryKind::Sentence | BoundaryKind::Paragraph => {
            -if group.strong_boundary {
                v5_f32("boundary.strong_falling", 0.30)
            } else {
                v5_f32("boundary.falling", 0.22)
            }
        }
    }
}

fn natural_v5_asymmetric_event(time: f32, event: &NaturalV5Event) -> f32 {
    let delta = time - event.center;
    let sigma = if delta < 0.0 {
        event.rise_sigma
    } else {
        event.fall_sigma
    };
    event.amplitude * (-0.5 * (delta / sigma).powi(2)).exp()
}

fn natural_v5_candidate_pitch(point: &NaturalV5PitchPoint, residual_scale: f32) -> f32 {
    let candidate = point.baseline
        + point.residual * point.gain * residual_scale
        + point.accent_event
        + point.boundary_event;
    point
        .continuity_anchor
        .map_or(candidate, |anchor| anchor + (candidate - anchor) * 0.5)
}

fn is_nucleus_member(role: MoraRole) -> bool {
    matches!(
        role,
        MoraRole::Nucleus | MoraRole::ReducedNucleus | MoraRole::GlideTail | MoraRole::LengthTail
    )
}

fn is_inserted_vowel(role: MoraRole) -> bool {
    matches!(
        role,
        MoraRole::InsertedCluster
            | MoraRole::InsertedFinal
            | MoraRole::InsertedOnset
            | MoraRole::InsertedCoda
    )
}

fn quantile_range(values: &[f32]) -> f32 {
    if values.len() < 2 {
        return 0.0;
    }
    let mut sorted = values
        .iter()
        .copied()
        .filter(|value| value.is_finite())
        .collect::<Vec<_>>();
    if sorted.len() < 2 {
        return 0.0;
    }
    sorted.sort_by(f32::total_cmp);
    let q10 = sorted[((sorted.len() - 1) as f32 * 0.10).round() as usize];
    let q90 = sorted[((sorted.len() - 1) as f32 * 0.90).round() as usize];
    (q90 - q10).max(0.0)
}

fn pitch_stddev(values: &[f32]) -> f32 {
    if values.len() < 2 {
        return 0.0;
    }
    let mean = values.iter().sum::<f32>() / values.len() as f32;
    (values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f32>()
        / values.len() as f32)
        .sqrt()
}

fn mean_value(values: &[f32]) -> f32 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f32>() / values.len() as f32
    }
}

fn v5_f32(path: &str, fallback: f32) -> f32 {
    static CONFIG: OnceLock<toml::Value> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        toml::from_str(NATURAL_V5_PROSODY)
            .expect("NaturalV5 prosody configuration must be valid TOML")
    });
    path.split('.')
        .try_fold(config, |value, key| value.get(key))
        .and_then(toml::Value::as_float)
        .map(|value| value as f32)
        .unwrap_or(fallback)
}

fn v4_boundary_tone(group: &ProsodicGroup) -> f32 {
    match group.boundary {
        BoundaryKind::None => -0.16,
        BoundaryKind::Minor => 0.0,
        BoundaryKind::Comma | BoundaryKind::Clause => {
            (v4_f32("pitch.continuing_min", 0.05) + v4_f32("pitch.continuing_max", 0.12)) * 0.5
        }
        BoundaryKind::Sentence if group.contour == ContourKind::Rising => {
            (v4_f32("pitch.rising_min", 0.12) + v4_f32("pitch.rising_max", 0.25)) * 0.5
        }
        BoundaryKind::Sentence | BoundaryKind::Paragraph => {
            -((v4_f32("pitch.falling_min", 0.15) + v4_f32("pitch.falling_max", 0.25)) * 0.5)
        }
    }
}

fn v4_f32(path: &str, fallback: f32) -> f32 {
    static CONFIG: OnceLock<toml::Value> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        toml::from_str(NATURAL_V4_PROSODY)
            .expect("NaturalV4 prosody configuration must be valid TOML")
    });
    path.split('.')
        .try_fold(config, |value, key| value.get(key))
        .and_then(toml::Value::as_float)
        .map(|value| value as f32)
        .unwrap_or(fallback)
}

fn apply_natural_v3_corrections(
    phrases: &mut [serde_json::Value],
    corrections: &[EnglishCorrection],
) {
    for correction in corrections {
        let Some(phrase) = phrases.get_mut(correction.phrase) else {
            continue;
        };
        let Some(moras) = phrase
            .get_mut("moras")
            .and_then(serde_json::Value::as_array_mut)
            .and_then(|moras| moras.get_mut(correction.moras.clone()))
        else {
            tracing::debug!(
                word_id = correction.word_id,
                "NaturalV3 skipped a correction whose mora range was outside the phrase"
            );
            continue;
        };
        if moras.len() != correction.plan.len()
            || moras.iter().zip(&correction.plan).any(|(mora, planned)| {
                mora.get("text").and_then(serde_json::Value::as_str) != Some(planned.text.as_str())
            })
        {
            tracing::debug!(
                word_id = correction.word_id,
                "NaturalV3 skipped a correction whose exact mora alignment was unavailable"
            );
            continue;
        }
        let original_lengths = moras
            .iter()
            .map(|mora| {
                mora.get("vowel_length")
                    .and_then(serde_json::Value::as_f64)
                    .map(|value| value as f32)
            })
            .collect::<Option<Vec<_>>>();
        let Some(original_lengths) = original_lengths.filter(|lengths| {
            lengths
                .iter()
                .all(|length| length.is_finite() && *length > 0.0)
        }) else {
            tracing::warn!(
                word_id = correction.word_id,
                "NaturalV3 kept CORE duration and pitch because baseline duration was invalid"
            );
            continue;
        };
        let mut updates = original_lengths.clone();
        let mut handled = vec![false; correction.plan.len()];
        for (head_index, head) in correction.plan.iter().enumerate() {
            if !matches!(head.role, MoraRole::Nucleus | MoraRole::ReducedNucleus) {
                continue;
            }
            let Some(nucleus_id) = head.nucleus_id else {
                continue;
            };
            let members = correction
                .plan
                .iter()
                .enumerate()
                .filter_map(|(index, member)| {
                    (member.nucleus_id == Some(nucleus_id)
                        && matches!(
                            member.role,
                            MoraRole::Nucleus
                                | MoraRole::ReducedNucleus
                                | MoraRole::GlideTail
                                | MoraRole::LengthTail
                        ))
                    .then_some(index)
                })
                .collect::<Vec<_>>();
            if members.is_empty() || handled[head_index] {
                continue;
            }
            let originals = members
                .iter()
                .map(|index| original_lengths[*index])
                .collect::<Vec<_>>();
            let mut scale = v3_nucleus_duration_scale(head);
            let total = originals.iter().sum::<f32>();
            // A nucleus that CORE already made shorter than 25 ms is left at its
            // original total rather than being lengthened by a stress multiplier.
            if scale > 1.0 && originals.iter().any(|length| *length < 0.025) {
                scale = 1.0;
            }
            let target = total * scale;
            let ratios = nucleus_ratios(head.nucleus_phone.as_deref(), members.len());
            let allocation = allocate_v3_nucleus_budget(target, &ratios, &originals, scale);
            for (index, length) in members.into_iter().zip(allocation) {
                updates[index] = length;
                handled[index] = true;
            }
        }
        for (index, planned) in correction.plan.iter().enumerate() {
            if handled[index] {
                continue;
            }
            let scale = match planned.role {
                MoraRole::InsertedCluster | MoraRole::InsertedOnset | MoraRole::InsertedCoda => {
                    0.50
                }
                MoraRole::InsertedFinal => 0.40,
                _ => 1.00,
            };
            let original = original_lengths[index];
            updates[index] = if scale < 1.0 {
                (original * scale).max(original.min(0.025)).min(original)
            } else {
                original
            };
        }
        let duration_changes = moras
            .iter()
            .zip(&correction.plan)
            .zip(&original_lengths)
            .zip(&updates)
            .map(|(((mora, planned), before), after)| {
                (
                    planned.text.as_str(),
                    before,
                    after,
                    mora.get("pitch").and_then(serde_json::Value::as_f64),
                )
            })
            .collect::<Vec<_>>();
        for (mora, (planned, vowel_length)) in moras
            .iter_mut()
            .zip(correction.plan.iter().zip(updates.iter().copied()))
        {
            mora["vowel_length"] = serde_json::json!(vowel_length);
            if planned.role == MoraRole::SpecialClosure {
                mora["pitch"] = serde_json::json!(0.0);
            }
        }
        if correction.set_phrase_accent
            && let Some((index, _)) = correction
                .plan
                .iter()
                .enumerate()
                .filter(|(_, mora)| {
                    matches!(mora.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                })
                .min_by_key(|(_, mora)| match mora.stress {
                    Stress::Primary => 0,
                    Stress::Secondary => 1,
                    Stress::Unstressed => 2,
                    Stress::Unknown => 3,
                })
        {
            phrase["accent"] = serde_json::json!(correction.moras.start + index + 1);
        }
        tracing::debug!(
            word_id = correction.word_id,
            alignment_mode = correction.alignment_mode,
            source_range = %format!("{}..{}", correction.source_range.start, correction.source_range.end),
            duration_changes = ?duration_changes,
            "NaturalV3 applied duration-only corrections; CORE pitch remains the baseline"
        );
    }
}

fn v3_nucleus_duration_scale(nucleus: &MoraPlan) -> f32 {
    match nucleus.role {
        MoraRole::ReducedNucleus => 0.70,
        MoraRole::Nucleus => match nucleus.stress {
            Stress::Primary => 1.20,
            Stress::Secondary => 1.10,
            Stress::Unstressed => 0.85,
            Stress::Unknown => 1.00,
        },
        _ => 1.00,
    }
}

fn allocate_v3_nucleus_budget(
    target: f32,
    ratios: &[f32],
    originals: &[f32],
    scale: f32,
) -> Vec<f32> {
    if originals.is_empty() {
        return Vec::new();
    }
    let floors = originals
        .iter()
        .map(|length| length.min(0.025))
        .collect::<Vec<_>>();
    let ceilings = originals
        .iter()
        .map(|length| {
            if scale > 1.0 && *length >= 0.025 {
                target
            } else {
                *length
            }
        })
        .collect::<Vec<_>>();
    let floor_total = floors.iter().sum::<f32>();
    let ceiling_total = ceilings.iter().sum::<f32>();
    let target = target.clamp(floor_total, ceiling_total);
    let mut allocation = vec![0.0; originals.len()];
    let mut active = (0..originals.len()).collect::<Vec<_>>();
    let mut remaining = target;
    let mut fixed_total = 0.0;
    while !active.is_empty() {
        let total_weight = active
            .iter()
            .map(|index| ratios.get(*index).copied().unwrap_or(1.0).max(0.0001))
            .sum::<f32>();
        let mut fixed = Vec::new();
        for index in &active {
            let weight = ratios.get(*index).copied().unwrap_or(1.0).max(0.0001);
            let proposed = remaining * weight / total_weight;
            if proposed < floors[*index] {
                allocation[*index] = floors[*index];
                fixed.push(*index);
            } else if proposed > ceilings[*index] {
                allocation[*index] = ceilings[*index];
                fixed.push(*index);
            }
        }
        if fixed.is_empty() {
            for index in &active {
                let weight = ratios.get(*index).copied().unwrap_or(1.0).max(0.0001);
                allocation[*index] = remaining * weight / total_weight;
            }
            break;
        } else {
            fixed_total += fixed.iter().map(|index| allocation[*index]).sum::<f32>();
            remaining = (target - fixed_total).max(0.0);
            active.retain(|index| !fixed.contains(index));
        }
    }
    let difference = target - allocation.iter().sum::<f32>();
    if difference.abs() > 0.000_001 {
        if let Some(index) = (0..allocation.len())
            .find(|index| allocation[*index] + difference >= floors[*index] - 0.000_001)
            .filter(|index| allocation[*index] + difference <= ceilings[*index] + 0.000_001)
        {
            allocation[index] += difference;
        }
    }
    allocation
}

#[derive(Clone)]
struct NaturalV2Mora {
    phrase: usize,
    index: usize,
    plan: MoraPlan,
    length: f32,
    pitch: f32,
    vowel: String,
}

fn apply_natural_v2_corrections(
    phrases: &mut [serde_json::Value],
    corrections: &[EnglishCorrection],
) {
    let mut baseline = HashMap::<usize, Vec<(f32, f32)>>::new();
    for (phrase_index, phrase) in phrases.iter().enumerate() {
        let Some(moras) = phrase.get("moras").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let points = moras
            .iter()
            .map(|mora| {
                let length = mora
                    .get("vowel_length")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let pitch = mora
                    .get("pitch")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0) as f32;
                (length, pitch)
            })
            .collect();
        baseline.insert(phrase_index, points);
    }

    let mut aligned_words = Vec::<(usize, &EnglishCorrection, Vec<NaturalV2Mora>)>::new();
    for (correction_index, correction) in corrections.iter().enumerate() {
        let Some(moras) = phrases
            .get(correction.phrase)
            .and_then(|phrase| phrase.get("moras"))
            .and_then(serde_json::Value::as_array)
            .and_then(|moras| moras.get(correction.moras.clone()))
        else {
            tracing::debug!(
                word_id = correction.word_id,
                "NaturalV2 skipped a word whose mora range was outside the phrase"
            );
            continue;
        };
        if moras.len() != correction.plan.len()
            || moras.iter().zip(&correction.plan).any(|(mora, plan)| {
                mora.get("text").and_then(serde_json::Value::as_str) != Some(plan.text.as_str())
            })
        {
            tracing::debug!(
                word_id = correction.word_id,
                "NaturalV2 skipped a word whose mora alignment was not exact"
            );
            continue;
        }
        let entries = moras
            .iter()
            .zip(&correction.plan)
            .enumerate()
            .map(|(offset, (mora, plan))| {
                let length = mora
                    .get("vowel_length")
                    .and_then(serde_json::Value::as_f64)? as f32;
                let pitch = mora.get("pitch").and_then(serde_json::Value::as_f64)? as f32;
                let vowel = mora.get("vowel").and_then(serde_json::Value::as_str)?;
                (length.is_finite() && length > 0.0 && pitch.is_finite()).then(|| NaturalV2Mora {
                    phrase: correction.phrase,
                    index: correction.moras.start + offset,
                    plan: plan.clone(),
                    length,
                    pitch,
                    vowel: vowel.to_owned(),
                })
            })
            .collect::<Option<Vec<_>>>();
        let Some(entries) = entries else {
            tracing::warn!(
                word_id = correction.word_id,
                "NaturalV2 kept CORE values because a baseline duration or pitch was invalid"
            );
            continue;
        };
        aligned_words.push((correction_index, correction, entries));
    }

    let mut length_updates = HashMap::<(usize, usize), f32>::new();
    let mut pitch_updates = HashMap::<(usize, usize), f32>::new();
    for (_, correction, entries) in &aligned_words {
        for entry in entries {
            let scale = match entry.plan.role {
                MoraRole::InsertedOnset | MoraRole::InsertedCluster => {
                    Some(profile_f32("duration.inserted_onset", 0.50))
                }
                MoraRole::InsertedCoda => Some(profile_f32("duration.inserted_coda", 0.50)),
                MoraRole::InsertedFinal => Some(profile_f32("duration.inserted_final", 0.40)),
                _ => None,
            };
            if let Some(scale) = scale {
                let floor = profile_f32("duration.floor_seconds", 0.025).min(entry.length);
                length_updates.insert(
                    (entry.phrase, entry.index),
                    (entry.length * scale).max(floor).min(entry.length),
                );
            }
        }

        let mut nuclei = std::collections::BTreeMap::<usize, Vec<usize>>::new();
        for (local_index, entry) in entries.iter().enumerate() {
            if matches!(
                entry.plan.role,
                MoraRole::Nucleus
                    | MoraRole::ReducedNucleus
                    | MoraRole::GlideTail
                    | MoraRole::LengthTail
            ) && let Some(nucleus_id) = entry.plan.nucleus_id
            {
                nuclei.entry(nucleus_id).or_default().push(local_index);
            }
        }
        let mut corrected_heads = HashMap::<usize, f32>::new();
        let mut group_members = HashMap::<usize, Vec<usize>>::new();
        for (nucleus_id, local_indices) in nuclei {
            let Some(&head_index) = local_indices.iter().find(|index| {
                matches!(
                    entries[**index].plan.role,
                    MoraRole::Nucleus | MoraRole::ReducedNucleus
                )
            }) else {
                continue;
            };
            let head = &entries[head_index];
            let total = local_indices
                .iter()
                .map(|index| entries[*index].length)
                .sum::<f32>();
            if !total.is_finite() || total <= 0.0 {
                continue;
            }
            let stress_scale = match (head.plan.nucleus_phone.as_deref(), head.plan.stress) {
                (Some("AH"), Stress::Unstressed) => profile_f32("duration.ah0", 0.65),
                (Some("ER"), Stress::Unstressed) => profile_f32("duration.er0", 0.85),
                (_, Stress::Primary) => profile_f32("duration.primary_stress", 1.25),
                (_, Stress::Secondary) => profile_f32("duration.secondary_stress", 1.10),
                (_, Stress::Unstressed) => profile_f32("duration.unstressed", 0.85),
                (_, Stress::Unknown) => 1.0,
            };
            let multi_scale = if local_indices.len() > 1 {
                profile_f32("duration.multi_mora_nucleus_scale", 0.85)
            } else {
                1.0
            };
            let target = (total * stress_scale * multi_scale).clamp(
                total * profile_f32("duration.minimum_nucleus_ratio", 0.55),
                total * profile_f32("duration.maximum_nucleus_ratio", 1.40),
            );
            let ratios = nucleus_ratios(head.plan.nucleus_phone.as_deref(), local_indices.len());
            let floors = local_indices
                .iter()
                .map(|index| {
                    entries[*index]
                        .length
                        .min(profile_f32("duration.floor_seconds", 0.025))
                })
                .collect::<Vec<_>>();
            let allocated = allocate_nucleus_budget(target, &ratios, &floors);
            let mut corrected_head = head.pitch;
            for (group_offset, local_index) in local_indices.iter().enumerate() {
                let entry = &entries[*local_index];
                length_updates.insert(
                    (entry.phrase, entry.index),
                    allocated.get(group_offset).copied().unwrap_or(entry.length),
                );
                if matches!(
                    entry.plan.role,
                    MoraRole::Nucleus | MoraRole::ReducedNucleus
                ) {
                    corrected_head = corrected_pitch_for_nucleus(entry, &baseline);
                    if corrected_head > 0.0 {
                        pitch_updates.insert((entry.phrase, entry.index), corrected_head);
                    }
                }
            }
            if corrected_head > 0.0 {
                corrected_heads.insert(nucleus_id, corrected_head);
                group_members.insert(nucleus_id, local_indices);
            }
        }

        for (nucleus_id, local_indices) in &group_members {
            let Some(head_pitch) = corrected_heads.get(nucleus_id).copied() else {
                continue;
            };
            for (tail_offset, local_index) in local_indices.iter().enumerate() {
                let entry = &entries[*local_index];
                let drop = match entry.plan.role {
                    MoraRole::LengthTail => profile_f32("pitch.long_tail_drop", 0.03),
                    MoraRole::GlideTail => profile_f32("pitch.glide_tail_drop", 0.06),
                    _ => continue,
                } * (tail_offset.max(1) as f32);
                let value = project_nucleus_tail(entry.pitch, head_pitch - drop, head_pitch);
                pitch_updates.insert((entry.phrase, entry.index), value);
            }
        }

        for (local_index, entry) in entries.iter().enumerate() {
            if !matches!(
                entry.plan.role,
                MoraRole::InsertedOnset
                    | MoraRole::InsertedCoda
                    | MoraRole::InsertedFinal
                    | MoraRole::InsertedCluster
            ) || entry.pitch <= 0.0
                || entry.vowel.chars().any(char::is_uppercase)
            {
                continue;
            }
            let before = entries[..local_index].iter().rev().find_map(|candidate| {
                (matches!(
                    candidate.plan.role,
                    MoraRole::Nucleus | MoraRole::ReducedNucleus
                ))
                .then(|| {
                    candidate
                        .plan
                        .nucleus_id
                        .and_then(|id| corrected_heads.get(&id).copied())
                })
                .flatten()
            });
            let after = entries[local_index + 1..].iter().find_map(|candidate| {
                (matches!(
                    candidate.plan.role,
                    MoraRole::Nucleus | MoraRole::ReducedNucleus
                ))
                .then(|| {
                    candidate
                        .plan
                        .nucleus_id
                        .and_then(|id| corrected_heads.get(&id).copied())
                })
                .flatten()
            });
            let target = match (before, after) {
                (Some(before), Some(after)) => (before + after) / 2.0,
                (Some(value), None) | (None, Some(value)) => value,
                (None, None) => continue,
            };
            pitch_updates.insert(
                (entry.phrase, entry.index),
                blend_pitch(entry.pitch, target),
            );
        }

        if correction.set_phrase_accent {
            let nucleus = correction
                .plan
                .iter()
                .enumerate()
                .filter(|(_, mora)| {
                    matches!(mora.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                })
                .min_by_key(|(_, mora)| match mora.stress {
                    Stress::Primary => 0,
                    Stress::Secondary => 1,
                    Stress::Unstressed => 2,
                    Stress::Unknown => 3,
                })
                .map(|(index, _)| correction.moras.start + index + 1);
            if let Some(accent) = nucleus
                && let Some(phrase) = phrases.get_mut(correction.phrase)
            {
                phrase["accent"] = serde_json::json!(accent);
            }
        }

        let log_values = entries
            .iter()
            .map(|entry| {
                (
                    entry.plan.text.as_str(),
                    entry.plan.rule_id.as_str(),
                    entry.length,
                    length_updates
                        .get(&(entry.phrase, entry.index))
                        .copied()
                        .unwrap_or(entry.length),
                    entry.pitch,
                    pitch_updates
                        .get(&(entry.phrase, entry.index))
                        .copied()
                        .unwrap_or(entry.pitch),
                )
            })
            .collect::<Vec<_>>();
        tracing::debug!(
            word_id = correction.word_id,
            source_range = %format!("{}..{}", correction.source_range.start, correction.source_range.end),
            alignment_mode = correction.alignment_mode,
            moras = ?log_values,
            "NaturalV2 applied syllable duration and pitch corrections"
        );
    }

    for (phrase_index, mora_index) in length_updates
        .keys()
        .chain(pitch_updates.keys())
        .copied()
        .collect::<std::collections::HashSet<_>>()
    {
        let Some(mora) = phrases
            .get_mut(phrase_index)
            .and_then(|phrase| phrase.get_mut("moras"))
            .and_then(serde_json::Value::as_array_mut)
            .and_then(|moras| moras.get_mut(mora_index))
        else {
            continue;
        };
        if let Some(length) = length_updates.get(&(phrase_index, mora_index)) {
            mora["vowel_length"] = serde_json::json!(length);
        }
        if let Some(pitch) = pitch_updates.get(&(phrase_index, mora_index)) {
            mora["pitch"] = serde_json::json!(pitch);
        }
    }
}

fn corrected_pitch_for_nucleus(
    head: &NaturalV2Mora,
    baseline: &HashMap<usize, Vec<(f32, f32)>>,
) -> f32 {
    if head.pitch <= 0.0 || head.vowel.chars().any(char::is_uppercase) {
        return head.pitch;
    }
    let Some(points) = baseline.get(&head.phrase) else {
        return head.pitch;
    };
    let base = local_pitch_baseline(points, head.index);
    if base <= 0.0 {
        return head.pitch;
    }
    let prominence = match (head.plan.nucleus_phone.as_deref(), head.plan.stress) {
        (Some("AH"), Stress::Unstressed) => profile_f32("pitch.ah0_prominence", -0.07),
        (_, Stress::Primary) => profile_f32("pitch.primary_prominence", 0.10),
        (_, Stress::Secondary) => profile_f32("pitch.secondary_prominence", 0.05),
        (_, Stress::Unstressed) => profile_f32("pitch.unstressed_prominence", -0.04),
        (_, Stress::Unknown) => 0.0,
    };
    blend_pitch(head.pitch, base + prominence)
}

fn local_pitch_baseline(points: &[(f32, f32)], index: usize) -> f32 {
    let start = index.saturating_sub(3);
    let end = (index + 4).min(points.len());
    let mut weighted = 0.0;
    let mut weight = 0.0;
    for (length, pitch) in points[start..end].iter().copied() {
        if length.is_finite() && length > 0.0 && pitch.is_finite() && pitch > 0.0 {
            weighted += pitch * length;
            weight += length;
        }
    }
    if weight == 0.0 {
        0.0
    } else {
        weighted / weight
    }
}

fn blend_pitch(original: f32, target: f32) -> f32 {
    if !original.is_finite() || original <= 0.0 || !target.is_finite() {
        return original;
    }
    let alpha = profile_f32("pitch.blend", 0.65);
    let max_delta = profile_f32("pitch.max_delta", 0.25);
    original + (alpha * (target - original)).clamp(-max_delta, max_delta)
}

fn project_nucleus_tail(original: f32, target: f32, head: f32) -> f32 {
    if original <= 0.0 || !original.is_finite() || !target.is_finite() || !head.is_finite() {
        return original;
    }
    let max_delta = profile_f32("pitch.max_delta", 0.25);
    let low = (original - max_delta).max(head - 0.08);
    let high = (original + max_delta).min(head + 0.02);
    let projected = if low <= high {
        target.clamp(low, high)
    } else {
        tracing::debug!(
            original,
            head,
            "NaturalV2 pitch projection constraints were incompatible"
        );
        target.clamp(original - max_delta, original + max_delta)
    };
    blend_pitch(original, projected)
}

fn allocate_nucleus_budget(target: f32, ratios: &[f32], floors: &[f32]) -> Vec<f32> {
    if floors.is_empty() {
        return Vec::new();
    }
    let mut allocation = floors.to_vec();
    let target = target.max(floors.iter().sum::<f32>());
    let remaining = target - allocation.iter().sum::<f32>();
    if remaining > 0.000_001 {
        let total_weight = (0..floors.len())
            .map(|index| ratios.get(index).copied().unwrap_or(1.0).max(0.0001))
            .sum::<f32>();
        for index in 0..floors.len() {
            let weight = ratios.get(index).copied().unwrap_or(1.0).max(0.0001);
            allocation[index] += remaining * weight / total_weight;
        }
    }
    let allocated = allocation.iter().sum::<f32>();
    if let Some(last) = allocation.last_mut() {
        *last += target - allocated;
    }
    allocation
}

fn nucleus_ratios(phone: Option<&str>, count: usize) -> Vec<f32> {
    let configured = match phone {
        Some("AY" | "AW" | "OY") => profile_array("allocation.ay_aw_oy", &[0.75, 0.25]),
        Some("EY" | "OW") => profile_array("allocation.ey_ow", &[0.80, 0.20]),
        _ if count == 2 => profile_array("allocation.two_mora_length", &[0.55, 0.45]),
        _ => vec![1.0; count],
    };
    if configured.len() == count {
        configured
    } else {
        vec![1.0 / count.max(1) as f32; count]
    }
}

fn profile_f32(path: &str, fallback: f32) -> f32 {
    static PROFILE: OnceLock<toml::Value> = OnceLock::new();
    let profile = PROFILE.get_or_init(|| {
        toml::from_str(NATURAL_V2_PROFILES).expect("NaturalV2 prosody profiles must be valid TOML")
    });
    path.split('.')
        .try_fold(profile, |value, key| value.get(key))
        .and_then(toml::Value::as_float)
        .map(|value| value as f32)
        .unwrap_or(fallback)
}

fn profile_array(path: &str, fallback: &[f32]) -> Vec<f32> {
    static PROFILE: OnceLock<toml::Value> = OnceLock::new();
    let profile = PROFILE.get_or_init(|| {
        toml::from_str(NATURAL_V2_PROFILES).expect("NaturalV2 prosody profiles must be valid TOML")
    });
    path.split('.')
        .try_fold(profile, |value, key| value.get(key))
        .and_then(toml::Value::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(toml::Value::as_float)
                .map(|value| value as f32)
                .collect()
        })
        .unwrap_or_else(|| fallback.to_vec())
}

fn create_kana(phrases: &[AccentPhrase]) -> String {
    let mut text = String::new();
    for (i, phrase) in phrases.iter().enumerate() {
        for (j, mora) in phrase.moras.iter().enumerate() {
            if matches!(mora.vowel.to_string().as_str(), "A" | "E" | "I" | "O" | "U") {
                text.push('_');
            }
            text.push_str(&mora.text);
            if j + 1 == phrase.accent.get() {
                text.push('\'');
            }
        }
        if phrase.is_interrogative {
            text.push('？');
        }
        if i + 1 < phrases.len() {
            text.push(if phrase.pause_mora.is_some() {
                '、'
            } else {
                '/'
            });
        }
    }
    text
}

#[cfg(test)]
mod natural_v2_tests {
    use super::*;
    use serde_json::json;

    fn plan(
        text: &str,
        role: MoraRole,
        stress: Stress,
        nucleus_id: Option<usize>,
        syllable_id: usize,
        nucleus_phone: &str,
    ) -> MoraPlan {
        let (consonant, vowel) = frontend::legal_core_mora(text).unwrap_or((None, "u"));
        MoraPlan {
            text: text.to_owned(),
            consonant,
            vowel: Some(vowel),
            role,
            stress,
            nucleus_id,
            syllable_id,
            nucleus_phone: nucleus_id.map(|_| nucleus_phone.to_owned()),
            rule_id: "test_rule".to_owned(),
            phone_range: Some(0..1),
        }
    }

    fn planned_word(word_id: usize, source_range: std::ops::Range<usize>) -> PlannedEnglishWord {
        PlannedEnglishWord {
            word_id,
            source_range,
            pronunciation: ResolvedPronunciation {
                kana: String::new(),
                plan: None,
                source: frontend::PronunciationSource::CmuDictionary,
                variant_index: 0,
                ambiguous: false,
            },
        }
    }

    fn test_accent_phrase(texts: &[(&str, Option<&str>, &str)], accent: usize) -> AccentPhrase {
        let moras = texts
            .iter()
            .map(|(text, consonant, vowel)| {
                json!({
                    "text": text,
                    "consonant": consonant,
                    "consonant_length": consonant.map(|_| 0.02),
                    "vowel": vowel,
                    "vowel_length": 0.1,
                    "pitch": 5.0
                })
            })
            .collect::<Vec<_>>();
        serde_json::from_value(json!({
            "moras": moras,
            "accent": accent,
            "pause_mora": null,
            "is_interrogative": true
        }))
        .unwrap()
    }

    fn pause_length(pause: &voicevox_core::Mora) -> f64 {
        serde_json::to_value(pause).unwrap()["vowel_length"]
            .as_f64()
            .unwrap()
    }

    fn correction(plan: Vec<MoraPlan>, set_phrase_accent: bool) -> EnglishCorrection {
        EnglishCorrection {
            word_id: 0,
            source_range: 0..1,
            phrase: 0,
            moras: 0..plan.len(),
            plan,
            source: "test",
            alignment_mode: "exact",
            set_phrase_accent,
        }
    }

    #[test]
    fn natural_v1_script_fixture_values_remain_unchanged() {
        let input = json!({
            "accent_phrases": [{
                "moras": [
                    {"text":"ス", "consonant":"s", "consonant_length":0.02, "vowel":"u", "vowel_length":0.0677419603, "pitch":0.0},
                    {"text":"ク", "consonant":"k", "consonant_length":0.02, "vowel":"u", "vowel_length":0.0642663464, "pitch":5.96060848},
                    {"text":"リ", "consonant":"r", "consonant_length":0.02, "vowel":"i", "vowel_length":0.0809499994, "pitch":5.97914743},
                    {"text":"プ", "consonant":"p", "consonant_length":0.02, "vowel":"u", "vowel_length":0.0568891168, "pitch":0.0},
                    {"text":"ト", "consonant":"t", "consonant_length":0.02, "vowel":"o", "vowel_length":0.1384363770, "pitch":5.58407307}
                ],
                "accent":3,
                "pause_mora":null,
                "is_interrogative":false
            }],
            "speedScale":1.0,
            "pitchScale":0.0,
            "intonationScale":1.0,
            "volumeScale":1.0,
            "prePhonemeLength":0.1,
            "postPhonemeLength":0.1,
            "outputSamplingRate":24000,
            "outputStereo":false
        });
        let mut query: AudioQuery = serde_json::from_value(input).expect("valid test AudioQuery");
        let fixture_plan = vec![
            plan(
                "ス",
                MoraRole::InsertedCluster,
                Stress::Unknown,
                None,
                0,
                "",
            ),
            plan(
                "ク",
                MoraRole::InsertedCluster,
                Stress::Unknown,
                None,
                0,
                "",
            ),
            plan("リ", MoraRole::Nucleus, Stress::Primary, Some(0), 0, "IY"),
            plan(
                "プ",
                MoraRole::InsertedCluster,
                Stress::Unknown,
                None,
                0,
                "",
            ),
            plan("ト", MoraRole::InsertedFinal, Stress::Unknown, None, 0, ""),
        ];

        apply_english_corrections(
            &mut query,
            &[EnglishCorrection {
                word_id: 0,
                source_range: 0..1,
                phrase: 0,
                moras: 0..5,
                plan: fixture_plan,
                source: "script_fixture",
                alignment_mode: "exact",
                set_phrase_accent: false,
            }],
            EnglishMode::NaturalV1,
        )
        .expect("NaturalV1 correction should preserve a valid AudioQuery");

        let phrase = &query.accent_phrases[0];
        let expected_lengths = [
            0.0338709801_f32,
            0.0321331732,
            0.1011874992,
            0.0284445584,
            0.0553745508,
        ];
        let expected_pitches = [0.0_f32, 5.96060848, 6.07914743, 0.0, 5.58407307];
        for ((mora, expected_length), expected_pitch) in phrase
            .moras
            .iter()
            .zip(expected_lengths)
            .zip(expected_pitches)
        {
            assert!((mora.vowel_length.get() - expected_length).abs() < 0.000_001);
            assert!((mora.pitch.get() - expected_pitch).abs() < 0.000_01);
        }
    }

    #[test]
    fn natural_v4_analyzes_words_pos_and_sentence_boundaries() {
        let text = "The engine works, because it is fast. Does it work?";
        let spans = english_spans(text);
        let prosody = EnglishSentenceProsody::analyze(text, &spans);
        assert_eq!(prosody.groups.len(), 3);
        assert_eq!(prosody.groups[0].boundary, BoundaryKind::Comma);
        assert_eq!(prosody.groups[0].nuclear_accent, Some(2));
        assert_eq!(prosody.groups[1].boundary, BoundaryKind::Sentence);
        assert_eq!(prosody.groups[2].contour, ContourKind::Rising);
        assert_eq!(prosody.words[0].pos, EnglishPartOfSpeech::Determiner);
        assert_eq!(prosody.words[1].pos, EnglishPartOfSpeech::Noun);
        assert!((prosody.words[0].prominence - 0.10).abs() < f32::EPSILON);
        assert!((prosody.words[1].prominence - 1.0).abs() < f32::EPSILON);

        let clause_text = "We compile and it runs.";
        let clause_spans = english_spans(clause_text);
        let clause_prosody = EnglishSentenceProsody::analyze(clause_text, &clause_spans);
        assert_eq!(clause_prosody.groups.len(), 2);
        assert_eq!(clause_prosody.groups[0].boundary, BoundaryKind::Clause);

        let list_text = "server and client compile.";
        let list_spans = english_spans(list_text);
        let list_prosody = EnglishSentenceProsody::analyze(list_text, &list_spans);
        assert_eq!(list_prosody.groups.len(), 1);
    }

    #[test]
    fn natural_v4_suppresses_closures_in_weak_function_words() {
        let text = "of";
        let spans = english_spans(text);
        let mut sentence = EnglishSentenceProsody::analyze(text, &spans);
        let closure = plan(
            "ッ",
            MoraRole::SpecialClosure,
            Stress::Unknown,
            None,
            0,
            "AH1",
        );
        let final_mora = plan("ブ", MoraRole::InsertedFinal, Stress::Unknown, None, 0, "");
        let mut words = vec![PlannedEnglishWord {
            word_id: 0,
            source_range: spans[0].clone(),
            pronunciation: ResolvedPronunciation {
                kana: "アッブ".to_owned(),
                plan: Some(vec![closure, final_mora]),
                source: frontend::PronunciationSource::CmuDictionary,
                variant_index: 0,
                ambiguous: false,
            },
        }];
        suppress_weak_word_closures(&mut words, &sentence);
        sentence.attach_plans(&words);
        let first_plan = words[0].pronunciation.plan.as_ref().unwrap();
        assert!(
            !first_plan
                .iter()
                .any(|mora| mora.role == MoraRole::SpecialClosure)
        );
        assert_eq!(words[0].pronunciation.kana, "ブ");

        let text = "voice";
        let spans = english_spans(text);
        let sentence = EnglishSentenceProsody::analyze(text, &spans);
        let mut voiced_closure = plan(
            "ッ",
            MoraRole::SpecialClosure,
            Stress::Unknown,
            None,
            0,
            "AA1",
        );
        voiced_closure.rule_id = "coda_closure_V".to_owned();
        let mut words = vec![PlannedEnglishWord {
            word_id: 0,
            source_range: spans[0].clone(),
            pronunciation: ResolvedPronunciation {
                kana: "ボッ".to_owned(),
                plan: Some(vec![voiced_closure]),
                source: frontend::PronunciationSource::CmuDictionary,
                variant_index: 0,
                ambiguous: false,
            },
        }];
        suppress_weak_word_closures(&mut words, &sentence);
        assert!(
            words[0]
                .pronunciation
                .plan
                .as_ref()
                .unwrap()
                .iter()
                .all(|mora| mora.role != MoraRole::SpecialClosure)
        );
    }

    #[test]
    fn natural_v4_adds_pauses_at_comma_and_terminal_sentence_only() {
        let text = "hello, world.";
        let spans = english_spans(text);
        let sentence = EnglishSentenceProsody::analyze(text, &spans);
        let words = vec![
            planned_word(0, spans[0].clone()),
            planned_word(1, spans[1].clone()),
        ];
        let mut phrases = vec![
            test_accent_phrase(&[("ハ", Some("h"), "a")], 1),
            test_accent_phrase(&[("ワ", Some("w"), "a")], 1),
        ];
        apply_v4_preinference_boundaries(
            &mut phrases,
            &words,
            &[(0, 0..1), (1, 1..2)],
            &sentence,
            text,
        );
        assert!((pause_length(phrases[0].pause_mora.as_ref().unwrap()) - 0.12).abs() < 1e-6);
        assert!((pause_length(phrases[1].pause_mora.as_ref().unwrap()) - 0.18).abs() < 1e-6);

        let text = "hello world";
        let spans = english_spans(text);
        let sentence = EnglishSentenceProsody::analyze(text, &spans);
        let mut phrases = vec![
            test_accent_phrase(&[("ハ", Some("h"), "a")], 1),
            test_accent_phrase(&[("ワ", Some("w"), "a")], 1),
        ];
        apply_v4_preinference_boundaries(
            &mut phrases,
            &words,
            &[(0, 0..1), (1, 1..2)],
            &sentence,
            text,
        );
        assert!(phrases.iter().all(|phrase| phrase.pause_mora.is_none()));
    }

    #[test]
    fn natural_v4_uses_sentence_pause_and_core_relative_nucleus_pitch() {
        let text = "hello.";
        let spans = english_spans(text);
        let plan = vec![plan(
            "ア",
            MoraRole::Nucleus,
            Stress::Primary,
            Some(0),
            0,
            "AE",
        )];
        let words = vec![PlannedEnglishWord {
            word_id: 0,
            source_range: spans[0].clone(),
            pronunciation: ResolvedPronunciation {
                kana: "ア".to_owned(),
                plan: Some(plan.clone()),
                source: frontend::PronunciationSource::CmuDictionary,
                variant_index: 0,
                ambiguous: false,
            },
        }];
        let mut sentence = EnglishSentenceProsody::analyze(text, &spans);
        sentence.attach_plans(&words);
        let phrase = test_accent_phrase(&[("ア", None, "a")], 1);
        let input = json!({
            "accent_phrases": [phrase],
            "speedScale": 1.0,
            "pitchScale": 0.0,
            "intonationScale": 1.0,
            "volumeScale": 1.0,
            "prePhonemeLength": 0.1,
            "postPhonemeLength": 0.1,
            "outputSamplingRate": 24000,
            "outputStereo": false
        });
        let mut query: AudioQuery = serde_json::from_value(input).unwrap();
        let baseline_pitch = query.accent_phrases[0].moras[0].pitch.get();
        let correction = EnglishCorrection {
            word_id: 0,
            source_range: spans[0].clone(),
            phrase: 0,
            moras: 0..1,
            plan,
            source: "v4_fixture",
            alignment_mode: "split_safe",
            set_phrase_accent: false,
        };
        apply_natural_v4_prosody(&mut query, &[correction], &sentence).unwrap();
        let mora = &query.accent_phrases[0].moras[0];
        assert!(mora.vowel_length.get() >= 0.110);
        assert_ne!(mora.pitch.get(), baseline_pitch);
        assert_eq!(query.accent_phrases[0].accent.get(), 1);
    }

    #[test]
    fn natural_v5_preserves_core_pitch_residuals_and_keeps_unvoiced_pitch_zero() {
        let text = "hello.";
        let spans = english_spans(text);
        let sentence = EnglishSentenceProsody::analyze(text, &spans);
        let mut phrase = serde_json::to_value(test_accent_phrase(
            &[
                ("ア", None, "a"),
                ("イ", None, "i"),
                ("ッ", None, "N"),
                ("ウ", None, "u"),
                ("エ", None, "e"),
                ("オ", None, "o"),
                ("ニ", None, "i"),
            ],
            1,
        ))
        .unwrap();
        let original = [4.75_f32, 5.0, 0.0, 5.35, 5.05, 5.20, 4.85];
        for (index, pitch) in original.into_iter().enumerate() {
            phrase["moras"][index]["pitch"] = json!(pitch);
        }
        let input = json!({
            "accent_phrases": [phrase],
            "speedScale": 1.0,
            "pitchScale": 0.0,
            "intonationScale": 1.0,
            "volumeScale": 1.0,
            "prePhonemeLength": 0.1,
            "postPhonemeLength": 0.1,
            "outputSamplingRate": 24000,
            "outputStereo": false
        });
        let baseline: AudioQuery = serde_json::from_value(input).unwrap();
        let mut value = serde_json::to_value(&baseline).unwrap();
        let roles = [
            MoraRole::Nucleus,
            MoraRole::LengthTail,
            MoraRole::SpecialClosure,
            MoraRole::Nucleus,
            MoraRole::LengthTail,
            MoraRole::Nucleus,
        ];
        let syllable_ids = [0, 0, 1, 1, 1, 2];
        let refs = roles
            .into_iter()
            .enumerate()
            .map(|(index, role)| NaturalV4MoraRef {
                phrase: 0,
                index,
                word_id: 0,
                group_id: 0,
                syllable_id: syllable_ids[index],
                role,
                stress: Stress::Primary,
                prominence: 0.9,
                is_nuclear_word: true,
                duration: 0.12,
            })
            .collect::<Vec<_>>();

        apply_natural_v5_pitch(&baseline, &mut value, &refs, &sentence).unwrap();
        let pitches = value["accent_phrases"][0]["moras"]
            .as_array()
            .unwrap()
            .iter()
            .map(|mora| mora["pitch"].as_f64().unwrap() as f32)
            .collect::<Vec<_>>();
        assert_eq!(pitches[2], 0.0);
        assert_eq!(pitches[6], original[6]);
        assert!(
            pitches[0..2]
                .iter()
                .any(|pitch| (pitch - pitches[0]).abs() > 0.02)
        );
        assert!(
            pitches[3..]
                .iter()
                .any(|pitch| (pitch - pitches[3]).abs() > 0.02)
        );
        for (before, after) in original.into_iter().zip(pitches) {
            if before > 0.0 {
                assert!((after - before).abs() <= v5_f32("pitch.max_pitch_delta", 0.40) + 0.0001);
            }
        }
    }

    #[test]
    fn natural_v5_uses_weak_function_gain_and_inserted_vowels_remain_unstressed() {
        let text = "the";
        let spans = english_spans(text);
        let sentence = EnglishSentenceProsody::analyze(text, &spans);
        let syllable = NaturalV5Syllable {
            word_id: 0,
            syllable_id: 0,
            center: 0.1,
            duration: 0.2,
            original_pitch: 5.0,
            baseline_pitch: 4.9,
            stress: Stress::Primary,
            reduced: false,
            prominence: 0.1,
            is_nuclear_word: false,
            point_indices: vec![],
        };
        let gain = natural_v5_syllable_gain(&syllable, &sentence.words[0]);
        assert!((gain - 0.60).abs() < f32::EPSILON);
        assert!(is_inserted_vowel(MoraRole::InsertedFinal));
        assert!(!is_nucleus_member(MoraRole::InsertedFinal));
        let inserted = NaturalV5PitchPoint {
            reference: NaturalV4MoraRef {
                phrase: 0,
                index: 0,
                word_id: 0,
                group_id: 0,
                syllable_id: 0,
                role: MoraRole::InsertedFinal,
                stress: Stress::Unstressed,
                prominence: 0.0,
                is_nuclear_word: false,
                duration: 0.05,
            },
            time: 0.1,
            original: 5.3,
            baseline: 5.0,
            residual: 0.3,
            gain: 0.4,
            accent_event: 0.0,
            boundary_event: 0.0,
            continuity_anchor: Some(5.0),
        };
        assert!((natural_v5_candidate_pitch(&inserted, 1.0) - 5.06).abs() < 0.0001);
        assert_eq!(v5_f32("pitch.baseline_sigma_seconds", 0.0), 0.35);
    }

    #[test]
    fn nucleus_budget_respects_ratios_floors_and_total_duration() {
        let ratios = nucleus_ratios(Some("AY"), 2);
        let allocation = allocate_nucleus_budget(1.0, &ratios, &[0.03, 0.03]);
        assert_eq!(allocation.len(), 2);
        assert!(allocation.iter().all(|value| *value >= 0.03));
        assert!((allocation.iter().sum::<f32>() - 1.0).abs() < 0.000_001);
        assert!(allocation[0] > allocation[1]);

        let below_floor = allocate_nucleus_budget(0.02, &[0.5, 0.5], &[0.03, 0.03]);
        assert!(below_floor.iter().all(|value| *value >= 0.03));
        assert!((below_floor.iter().sum::<f32>() - 0.06).abs() < 0.000_001);
    }

    #[test]
    fn natural_v3_nucleus_allocation_keeps_ratios_and_protects_sub_floor_moras() {
        let diphthong = allocate_v3_nucleus_budget(0.24, &[0.75, 0.25], &[0.1, 0.1], 1.2);
        assert!((diphthong[0] - 0.18).abs() < 0.000_001);
        assert!((diphthong[1] - 0.06).abs() < 0.000_001);

        let already_short = allocate_v3_nucleus_budget(0.03, &[0.75, 0.25], &[0.02, 0.01], 1.0);
        assert_eq!(already_short, vec![0.02, 0.01]);

        let shortened = allocate_v3_nucleus_budget(0.084, &[0.55, 0.45], &[0.02, 0.1], 0.7);
        assert!(shortened[0] <= 0.02);
        assert!(shortened[1] <= 0.1);
        assert!((shortened.iter().sum::<f32>() - 0.084).abs() < 0.000_001);
    }

    #[test]
    fn natural_v3_changes_duration_without_rewriting_core_pitch() {
        let mut phrases = vec![json!({
            "moras": [
                {"text":"ア", "vowel":"a", "vowel_length":0.1, "pitch":5.0},
                {"text":"イ", "vowel":"i", "vowel_length":0.1, "pitch":5.2}
            ],
            "accent":1
        })];
        let plan = vec![
            plan("ア", MoraRole::Nucleus, Stress::Primary, Some(0), 0, "AY"),
            plan("イ", MoraRole::GlideTail, Stress::Unknown, Some(0), 0, "AY"),
        ];
        apply_natural_v3_corrections(&mut phrases, &[correction(plan, false)]);
        let moras = phrases[0]["moras"].as_array().unwrap();
        let head = moras[0]["vowel_length"].as_f64().unwrap();
        let tail = moras[1]["vowel_length"].as_f64().unwrap();
        assert!((head + tail - 0.24).abs() < 0.000_001);
        assert!((head / (head + tail) - 0.75).abs() < 0.000_01);
        assert_eq!(moras[0]["pitch"].as_f64(), Some(5.0));
        assert_eq!(moras[1]["pitch"].as_f64(), Some(5.2));
    }

    #[test]
    fn natural_modes_separate_space_delimited_english_words_briefly() {
        assert!(separates_english_words(EnglishMode::NaturalV1));
        assert!(separates_english_words(EnglishMode::NaturalV2));
        assert!(separates_english_words(EnglishMode::NaturalV3));
        assert!(separates_english_words(EnglishMode::Kana));
        assert!(!separates_english_words(EnglishMode::NaturalV4));
        assert!(!separates_english_words(EnglishMode::Legacy));
        assert!(!separates_english_words(EnglishMode::Off));

        let words = vec![planned_word(0, 0..5), planned_word(1, 6..11)];
        let phrase = test_accent_phrase(
            &[
                ("ハ", Some("h"), "a"),
                ("ロ", Some("r"), "o"),
                ("ワ", Some("w"), "a"),
                ("ル", Some("r"), "u"),
            ],
            3,
        );
        let mut alignment = frontend::HaqumeiAlignment {
            phrases: vec![phrase],
            mora_owners: vec![vec![Some(0), Some(0), Some(1), Some(1)]],
        };
        apply_english_word_pauses(&mut alignment, &words, "hello world");

        assert_eq!(alignment.phrases.len(), 2);
        assert_eq!(alignment.phrases[0].moras.len(), 2);
        assert_eq!(alignment.phrases[1].moras.len(), 2);
        assert_eq!(alignment.phrases[0].accent.get(), 2);
        assert_eq!(alignment.phrases[1].accent.get(), 1);
        assert!(
            (pause_length(alignment.phrases[0].pause_mora.as_ref().unwrap()) - 0.06).abs() < 1e-6
        );
        assert!(alignment.phrases[1].pause_mora.is_none());
        assert!(!alignment.phrases[0].is_interrogative);
        assert!(alignment.phrases[1].is_interrogative);
        assert_eq!(
            alignment.mora_owners,
            vec![vec![Some(0), Some(0)], vec![Some(1), Some(1)]]
        );

        let mut split_safe_phrases = vec![
            test_accent_phrase(&[("ハ", Some("h"), "a")], 1),
            test_accent_phrase(&[("ワ", Some("w"), "a")], 1),
        ];
        apply_split_safe_english_word_pauses(
            &mut split_safe_phrases,
            &words,
            &[(0, 0..1), (1, 1..2)],
            "hello world",
        );
        assert!(
            (pause_length(split_safe_phrases[0].pause_mora.as_ref().unwrap()) - 0.06).abs() < 1e-6
        );

        let mut comma_alignment = frontend::HaqumeiAlignment {
            phrases: vec![test_accent_phrase(
                &[("ハ", Some("h"), "a"), ("ワ", Some("w"), "a")],
                2,
            )],
            mora_owners: vec![vec![Some(0), Some(1)]],
        };
        apply_english_word_pauses(
            &mut comma_alignment,
            &[planned_word(0, 0..5), planned_word(1, 7..12)],
            "hello, world",
        );
        assert_eq!(comma_alignment.phrases.len(), 1);
        assert!(comma_alignment.phrases[0].pause_mora.is_none());
    }

    #[test]
    fn pitch_protection_caps_adjustment_and_keeps_zero_unvoiced() {
        assert_eq!(blend_pitch(0.0, 6.0), 0.0);
        assert_eq!(project_nucleus_tail(0.0, 5.0, 5.0), 0.0);
        assert!(
            (blend_pitch(5.0, 6.0) - (5.0 + profile_f32("pitch.max_delta", 0.25))).abs()
                < 0.000_001
        );

        let points = vec![(0.1, 0.0), (0.1, 0.0)];
        assert_eq!(local_pitch_baseline(&points, 0), 0.0);
    }

    #[test]
    fn natural_v2_skips_ambiguous_mora_alignment_without_changing_baseline() {
        let mut phrases = vec![json!({
            "moras": [{
                "text":"オ", "vowel":"o", "vowel_length":0.1, "pitch":5.0
            }],
            "accent":1
        })];
        let baseline = phrases[0].clone();
        let planned = plan("ア", MoraRole::InsertedFinal, Stress::Unknown, None, 0, "");
        apply_natural_v2_corrections(&mut phrases, &[correction(vec![planned], false)]);
        assert_eq!(phrases[0], baseline);
    }

    #[test]
    fn natural_v2_keeps_unvoiced_nucleus_pitch_at_zero() {
        let mut phrases = vec![json!({
            "moras": [{
                "text":"ア", "vowel":"a", "vowel_length":0.1, "pitch":0.0
            }],
            "accent":1
        })];
        let planned = plan("ア", MoraRole::Nucleus, Stress::Primary, Some(0), 0, "AE");
        apply_natural_v2_corrections(&mut phrases, &[correction(vec![planned], false)]);
        let mora = &phrases[0]["moras"][0];
        assert_eq!(mora["pitch"].as_f64(), Some(0.0));
        assert!(mora["vowel_length"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn natural_v2_never_rewrites_japanese_moras_outside_the_exact_word_span() {
        let mut phrases = vec![json!({
            "moras": [
                {"text":"コ", "vowel":"o", "vowel_length":0.2, "pitch":5.0},
                {"text":"ン", "vowel":"N", "vowel_length":0.1, "pitch":0.0}
            ],
            "accent":1
        })];
        let baseline_japanese = phrases[0]["moras"][1].clone();
        let planned = plan("コ", MoraRole::Nucleus, Stress::Primary, Some(0), 0, "OW");
        apply_natural_v2_corrections(
            &mut phrases,
            &[EnglishCorrection {
                word_id: 0,
                source_range: 0..1,
                phrase: 0,
                moras: 0..1,
                plan: vec![planned],
                source: "test",
                alignment_mode: "exact",
                set_phrase_accent: false,
            }],
        );
        assert_eq!(phrases[0]["moras"][1], baseline_japanese);
    }

    #[test]
    fn natural_v2_reports_overlong_tokens_without_changing_legacy_resolution() {
        let word = "x".repeat(129);
        let message = natural_v2_input_error(&word).expect("NaturalV2 limit must be explicit");
        assert!(message.contains("limit is 128"));

        let legacy = resolve_word(&word, &HashMap::new(), None, false);
        assert_eq!(
            legacy.source,
            frontend::PronunciationSource::SpellingFallback
        );
    }
}
