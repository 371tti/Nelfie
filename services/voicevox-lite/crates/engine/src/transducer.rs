use std::{cmp::Ordering, collections::HashMap, sync::OnceLock};

use crate::frontend::{
    MoraPlan, MoraRole, Phone, PronunciationProfile, Stress, is_vowel, legal_core_cv,
    legal_core_cv_v3, legal_core_mora, legal_core_mora_v3, parse_phone, standalone_kana,
};

const WEIGHTS: &str = include_str!("../data/phonetic_weights.toml");
const V3_WEIGHTS: &str = include_str!("../data/phonetic_v3_weights.toml");

#[derive(Clone)]
struct Syllable {
    id: usize,
    onset: Vec<Phone>,
    nucleus: Phone,
    coda: Vec<Phone>,
}

#[derive(Clone)]
struct VowelPart {
    vowel: &'static str,
    display: Option<&'static str>,
    role: MoraRole,
}

#[derive(Clone)]
struct VowelChoice {
    parts: Vec<VowelPart>,
    cost: f32,
    rule: &'static str,
}

#[derive(Clone)]
struct Candidate {
    moras: Vec<MoraPlan>,
    cost: f32,
    tie: Vec<String>,
}

#[derive(Clone)]
struct MappingEdge {
    source_start: usize,
    source_end: usize,
    moras: Vec<MoraPlan>,
    cost: f32,
    rule_id: String,
    route_id: Option<usize>,
    segment_index: usize,
    segment_count: usize,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RouteState {
    Free,
    Active {
        route_id: usize,
        next_segment: usize,
    },
}

pub(crate) fn map_arpabet_v2(symbols: &[String]) -> Option<Vec<MoraPlan>> {
    if symbols.is_empty() || symbols.len() > 512 {
        return None;
    }
    let phones = symbols
        .iter()
        .enumerate()
        .map(|(index, symbol)| {
            let mut phone = parse_phone(symbol)?;
            phone.index = index;
            Some(phone)
        })
        .collect::<Option<Vec<_>>>()?;
    if !phones.iter().any(|phone| is_vowel(&phone.symbol)) {
        tracing::debug!(phones = ?symbols, "NaturalV2 has no syllable nucleus; spelling fallback selected");
        return None;
    }
    let syllables = syllabify(&phones)?;
    let mut paths = vec![Candidate {
        moras: Vec::new(),
        cost: 0.0,
        tie: Vec::new(),
    }];
    for syllable in &syllables {
        let candidates = syllable_candidates(syllable, &phones);
        if candidates.is_empty() {
            return None;
        }
        let mut next = Vec::new();
        for path in &paths {
            for (moras, cost) in &candidates {
                let mut combined = path.moras.clone();
                combined.extend(moras.iter().cloned());
                if combined.len() > (phones.len() * 2 + 16).min(1024) {
                    continue;
                }
                let mut tie = path.tie.clone();
                tie.extend(moras.iter().map(|mora| mora.rule_id.clone()));
                next.push(Candidate {
                    moras: combined,
                    cost: path.cost + cost,
                    tie,
                });
            }
        }
        next.sort_by(candidate_order);
        deduplicate(&mut next);
        next.truncate(max_paths());
        paths = next;
    }
    let candidate_summary = paths
        .iter()
        .map(|candidate| {
            (
                candidate.cost,
                plan_text(&candidate.moras),
                candidate
                    .moras
                    .iter()
                    .map(|mora| mora.rule_id.clone())
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    let best = paths.into_iter().next()?;
    if !covers_all_phones(&best.moras, phones.len()) {
        tracing::debug!(phones = ?symbols, "NaturalV2 source coverage failed; resolver fallback selected");
        return None;
    }
    let syllable_summary = syllables
        .iter()
        .map(|syllable| {
            format!(
                "{}|{}|{}",
                symbols_for(&syllable.onset),
                syllable.nucleus.symbol,
                symbols_for(&syllable.coda)
            )
        })
        .collect::<Vec<_>>();
    tracing::debug!(
        phones = ?symbols,
        syllables = ?syllable_summary,
        candidates = ?candidate_summary,
        selected_cost = best.cost,
        rules = ?best.moras.iter().map(|mora| mora.rule_id.as_str()).collect::<Vec<_>>(),
        mora_syllables = ?best.moras.iter().map(|mora| mora.syllable_id).collect::<Vec<_>>(),
        selected_moras = %plan_text(&best.moras),
        "NaturalV2 transducer selected a fully covered legal mora path"
    );
    Some(best.moras)
}

pub(crate) fn map_arpabet_v3(
    symbols: &[String],
    spelling: &str,
    profile: PronunciationProfile,
) -> Option<Vec<MoraPlan>> {
    map_arpabet_v3_top_k(symbols, spelling, profile, v3_normal_top_k())
        .into_iter()
        .next()
        .map(|(plan, _)| plan)
}

pub(crate) fn map_arpabet_v3_top_k(
    symbols: &[String],
    spelling: &str,
    profile: PronunciationProfile,
    limit: usize,
) -> Vec<(Vec<MoraPlan>, f32)> {
    if symbols.is_empty() || symbols.len() > 512 || limit == 0 {
        return Vec::new();
    }
    let Some(phones) = symbols
        .iter()
        .enumerate()
        .map(|(index, symbol)| {
            let mut phone = parse_phone(symbol)?;
            phone.index = index;
            Some(phone)
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Vec::new();
    };
    if !phones.iter().any(|phone| is_vowel(&phone.symbol)) {
        return Vec::new();
    }
    let spelling_ranges = align_spelling_to_phones(spelling, &phones);
    let Some(syllables) = syllabify_v3(&phones) else {
        return Vec::new();
    };
    let candidate_limit = v3_candidate_limit(limit);
    let max_phone_span = v3_integer("candidate.max_phone_span", 6).clamp(1, 6);
    let mut edges = vec![Vec::<MappingEdge>::new(); phones.len()];
    let mut next_route_id = 0;
    let syllable_candidates = syllables
        .iter()
        .map(|syllable| {
            syllable_candidates_v3(syllable, &phones, &spelling_ranges, spelling, profile)
        })
        .collect::<Vec<_>>();
    for (syllable_index, syllable) in syllables.iter().enumerate() {
        let source_start = syllable
            .onset
            .first()
            .map_or(syllable.nucleus.index, |phone| phone.index);
        let source_end = syllable
            .coda
            .last()
            .map_or(syllable.nucleus.index + 1, |phone| phone.index + 1);
        if source_end <= source_start {
            return Vec::new();
        }
        let rhotic_er_before_i =
            syllables
                .get(syllable_index.wrapping_sub(1))
                .is_some_and(|previous| {
                    previous.nucleus.symbol == "ER"
                        && previous.nucleus.stress == Stress::Unstressed
                        && syllable.nucleus.symbol == "IY"
                        && previous.nucleus.index + 1 == syllable.nucleus.index
                });
        let missing_r_cost = if rhotic_er_before_i {
            v3_weight("cost.rhotic_er_without_i_fusion", 0.8)
        } else {
            0.0
        };
        for (moras, cost) in &syllable_candidates[syllable_index] {
            if !covers_phone_range(&moras, source_start..source_end) {
                continue;
            }
            let rule_id = moras
                .iter()
                .map(|mora| mora.rule_id.as_str())
                .collect::<Vec<_>>()
                .join("+");
            push_mapping_edges(
                &mut edges,
                source_start,
                source_end,
                moras,
                cost + missing_r_cost,
                rule_id,
                max_phone_span,
                &mut next_route_id,
            );
        }
    }
    for pair_index in 0..syllables.len().saturating_sub(1) {
        let previous = &syllables[pair_index];
        let current = &syllables[pair_index + 1];
        if previous.nucleus.symbol != "ER"
            || previous.nucleus.stress != Stress::Unstressed
            || current.nucleus.symbol != "IY"
            || previous.nucleus.index + 1 != current.nucleus.index
        {
            continue;
        }
        let source_start = previous
            .onset
            .first()
            .map_or(previous.nucleus.index, |phone| phone.index);
        let source_end = current
            .coda
            .last()
            .map_or(current.nucleus.index + 1, |phone| phone.index + 1);
        if source_end <= source_start {
            continue;
        }
        for (previous_moras, previous_cost) in &syllable_candidates[pair_index] {
            for (current_moras, current_cost) in &syllable_candidates[pair_index + 1] {
                let Some(head_index) = current_moras.iter().position(|mora| {
                    mora.nucleus_id == Some(current.id)
                        && matches!(mora.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                        && mora.text == "イ"
                }) else {
                    continue;
                };
                let mut moras = previous_moras.clone();
                let mut rhotic_moras = current_moras.clone();
                let Some((consonant, vowel)) = legal_core_mora_v3("リ") else {
                    continue;
                };
                let head = &mut rhotic_moras[head_index];
                head.text = "リ".to_owned();
                head.consonant = consonant;
                head.vowel = Some(vowel);
                head.phone_range = Some(previous.nucleus.index..current.nucleus.index + 1);
                head.rule_id = "er0_before_i_rhotic_fusion".to_owned();
                moras.extend(rhotic_moras);
                if !covers_phone_range(&moras, source_start..source_end) {
                    continue;
                }
                let rule_id = moras
                    .iter()
                    .map(|mora| mora.rule_id.as_str())
                    .collect::<Vec<_>>()
                    .join("+");
                push_mapping_edges(
                    &mut edges,
                    source_start,
                    source_end,
                    &moras,
                    previous_cost + current_cost + v3_weight("cost.rhotic_er_before_i", 0.1),
                    rule_id,
                    max_phone_span,
                    &mut next_route_id,
                );
            }
        }
    }
    let edge_summary = edges
        .iter()
        .flatten()
        .map(|edge| {
            (
                edge.source_start,
                edge.source_end,
                plan_text(&edge.moras),
                edge.cost,
                edge.rule_id.as_str(),
                edge.route_id,
                edge.segment_index,
                edge.segment_count,
            )
        })
        .collect::<Vec<_>>();
    let mut paths_by_phone = vec![HashMap::<RouteState, Vec<Candidate>>::new(); phones.len() + 1];
    paths_by_phone[0].insert(
        RouteState::Free,
        vec![Candidate {
            moras: Vec::new(),
            cost: 0.0,
            tie: Vec::new(),
        }],
    );
    for source_start in 0..phones.len() {
        if paths_by_phone[source_start].is_empty() {
            continue;
        }
        for edge in &edges[source_start] {
            let source_paths = paths_by_phone[source_start]
                .iter()
                .filter_map(|(state, paths)| {
                    edge.next_state(*state)
                        .map(|next_state| (next_state, paths.clone()))
                })
                .collect::<Vec<_>>();
            for (next_state, source_paths) in source_paths {
                let next = paths_by_phone[edge.source_end]
                    .entry(next_state)
                    .or_default();
                for path in &source_paths {
                    let mut combined = path.moras.clone();
                    combined.extend(edge.moras.iter().cloned());
                    if combined.len() > (phones.len() * 2 + 16).min(1024) {
                        continue;
                    }
                    let mut tie = path.tie.clone();
                    tie.push(edge.rule_id.clone());
                    next.push(Candidate {
                        moras: combined,
                        cost: path.cost + edge.cost,
                        tie,
                    });
                }
                next.sort_by(candidate_order);
                deduplicate(next);
                next.truncate(candidate_limit);
            }
        }
    }
    let mut paths = paths_by_phone[phones.len()]
        .remove(&RouteState::Free)
        .unwrap_or_default();
    paths.retain(|candidate| {
        covers_all_phones(&candidate.moras, phones.len())
            && candidate
                .moras
                .iter()
                .all(|mora| mora.text == "ー" || legal_core_mora_v3(&mora.text).is_some())
    });
    paths.sort_by(candidate_order);
    let summary = paths
        .iter()
        .map(|path| (plan_text(&path.moras), path.cost))
        .collect::<Vec<_>>();
    let syllable_summary = syllables
        .iter()
        .map(|syllable| {
            format!(
                "{}|{}{}|{}",
                symbols_for(&syllable.onset),
                syllable.nucleus.symbol,
                match syllable.nucleus.stress {
                    Stress::Primary => "1",
                    Stress::Secondary => "2",
                    Stress::Unstressed => "0",
                    Stress::Unknown => "?",
                },
                symbols_for(&syllable.coda)
            )
        })
        .collect::<Vec<_>>();
    let selected_rules = paths
        .first()
        .map(|path| {
            path.moras
                .iter()
                .map(|mora| mora.rule_id.as_str())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    tracing::debug!(
        profile = profile.as_str(),
        phones = ?symbols,
        syllables = ?syllable_summary,
        spelling_alignment = ?phones.iter().zip(&spelling_ranges).map(|(phone, range)| {
            (phone.symbol.as_str(), range.as_ref().and_then(|range| spelling.get(range.clone())))
        }).collect::<Vec<_>>(),
        candidate_edges = ?edge_summary,
        top_candidates = ?summary,
        selected_moras = ?paths.first().map(|path| plan_text(&path.moras)),
        selected_rules = ?selected_rules,
        selected_cost = ?paths.first().map(|path| path.cost),
        "NaturalV3 selected a deterministic legal mora plan"
    );
    paths
        .into_iter()
        .take(limit)
        .map(|candidate| (candidate.moras, candidate.cost))
        .collect()
}

impl MappingEdge {
    fn next_state(&self, state: RouteState) -> Option<RouteState> {
        let Some(route_id) = self.route_id else {
            return (state == RouteState::Free).then_some(RouteState::Free);
        };
        if self.segment_index == 0 && state != RouteState::Free {
            return None;
        }
        if self.segment_index > 0
            && !matches!(
                state,
                RouteState::Active {
                    route_id: active_route,
                    next_segment,
                } if active_route == route_id && next_segment == self.segment_index
            )
        {
            return None;
        };
        if self.segment_index + 1 == self.segment_count {
            Some(RouteState::Free)
        } else {
            Some(RouteState::Active {
                route_id,
                next_segment: self.segment_index + 1,
            })
        }
    }
}

fn push_mapping_edges(
    edges: &mut [Vec<MappingEdge>],
    source_start: usize,
    source_end: usize,
    moras: &[MoraPlan],
    cost: f32,
    rule_id: String,
    max_phone_span: usize,
    next_route_id: &mut usize,
) {
    if source_end <= source_start || source_end > edges.len() {
        return;
    }
    let source_range = source_start..source_end;
    if source_range.len() <= max_phone_span {
        edges[source_start].push(MappingEdge {
            source_start,
            source_end,
            moras: moras.to_vec(),
            cost,
            rule_id,
            route_id: None,
            segment_index: 0,
            segment_count: 1,
        });
        return;
    }

    let Some(segments) = split_mapping_candidate(moras, source_range, max_phone_span) else {
        return;
    };
    let route_id = *next_route_id;
    *next_route_id += 1;
    let segment_count = segments.len();
    for (segment_index, (range, segment_moras)) in segments.into_iter().enumerate() {
        edges[range.start].push(MappingEdge {
            source_start: range.start,
            source_end: range.end,
            moras: segment_moras,
            cost: if segment_index == 0 { cost } else { 0.0 },
            rule_id: format!("{rule_id}#{}", segment_index + 1),
            route_id: Some(route_id),
            segment_index,
            segment_count,
        });
    }
}

fn split_mapping_candidate(
    moras: &[MoraPlan],
    source_range: std::ops::Range<usize>,
    max_phone_span: usize,
) -> Option<Vec<(std::ops::Range<usize>, Vec<MoraPlan>)>> {
    if source_range.is_empty() || max_phone_span == 0 {
        return None;
    }
    let ranges = moras
        .iter()
        .map(|mora| mora.phone_range.as_ref())
        .collect::<Option<Vec<_>>>()?;
    if ranges.iter().any(|range| {
        range.start >= range.end || range.start < source_range.start || range.end > source_range.end
    }) {
        return None;
    }

    let mut segments = Vec::new();
    let mut segment_start = source_range.start;
    while segment_start < source_range.end {
        let max_end = (segment_start + max_phone_span).min(source_range.end);
        let mut segment_end = max_end;
        while segment_end > segment_start
            && segment_end < source_range.end
            && ranges
                .iter()
                .any(|range| range.start < segment_end && segment_end < range.end)
        {
            segment_end -= 1;
        }
        if segment_end == segment_start {
            return None;
        }
        let segment_range = segment_start..segment_end;
        let segment_moras = moras
            .iter()
            .zip(&ranges)
            .filter(|(_, range)| {
                range.start >= segment_range.start && range.end <= segment_range.end
            })
            .map(|(mora, _)| mora.clone())
            .collect::<Vec<_>>();
        if segment_moras.is_empty() || !covers_phone_range(&segment_moras, segment_range.clone()) {
            return None;
        }
        segments.push((segment_range.clone(), segment_moras));
        segment_start = segment_range.end;
    }
    Some(segments)
}

fn syllable_candidates_v3(
    syllable: &Syllable,
    all_phones: &[Phone],
    spelling_ranges: &[Option<std::ops::Range<usize>>],
    spelling: &str,
    profile: PronunciationProfile,
) -> Vec<(Vec<MoraPlan>, f32)> {
    let mut result = Vec::new();
    for vowel_choice in vowel_choices_v3(syllable, all_phones, spelling_ranges, spelling, profile) {
        let Some(first_part) = vowel_choice.parts.first() else {
            continue;
        };
        for (prefix, attached, onset_cost, onset_rule, onset_range) in onset_candidates_v3(
            syllable,
            first_part.vowel,
            all_phones,
            spelling_ranges,
            spelling,
            profile,
        ) {
            let first_text = if attached.is_empty() {
                vowel_text(first_part.vowel).to_owned()
            } else if let Some(text) = legal_core_cv_v3(&attached, first_part.vowel) {
                text.to_owned()
            } else {
                vowel_text(first_part.vowel).to_owned()
            };
            let Some((consonant, vowel)) = legal_core_mora_v3(&first_text) else {
                continue;
            };
            let mut moras = prefix;
            let mut nucleus_range =
                onset_range.unwrap_or(syllable.nucleus.index..syllable.nucleus.index + 1);
            nucleus_range.start = nucleus_range.start.min(syllable.nucleus.index);
            nucleus_range.end = nucleus_range.end.max(syllable.nucleus.index + 1);
            moras.push(MoraPlan {
                text: first_text,
                consonant,
                vowel: Some(vowel),
                role: first_part.role,
                stress: syllable.nucleus.stress,
                nucleus_id: Some(syllable.id),
                syllable_id: syllable.id,
                nucleus_phone: Some(syllable.nucleus.symbol.clone()),
                rule_id: format!("{onset_rule}_{}", vowel_choice.rule),
                phone_range: Some(nucleus_range),
            });
            let mut anchor_vowel = vowel;
            for (tail_index, part) in vowel_choice.parts.iter().enumerate().skip(1) {
                let text = part.display.unwrap_or_else(|| vowel_text(part.vowel));
                let (consonant, mapped_vowel) = if text == "ー" {
                    (None, anchor_vowel)
                } else if let Some(mapping) = legal_core_mora_v3(text) {
                    mapping
                } else {
                    continue;
                };
                anchor_vowel = mapped_vowel;
                moras.push(MoraPlan {
                    text: text.to_owned(),
                    consonant,
                    vowel: Some(mapped_vowel),
                    role: part.role,
                    stress: Stress::Unknown,
                    nucleus_id: Some(syllable.id),
                    syllable_id: syllable.id,
                    nucleus_phone: Some(syllable.nucleus.symbol.clone()),
                    rule_id: format!("{}_tail_{tail_index}", vowel_choice.rule),
                    phone_range: Some(syllable.nucleus.index..syllable.nucleus.index + 1),
                });
            }
            for (coda, coda_cost) in coda_paths_v3(syllable, all_phones, profile) {
                let mut complete = moras.clone();
                complete.extend(coda.iter().cloned());
                result.push((complete, vowel_choice.cost + onset_cost + coda_cost));
            }
        }
    }
    result.sort_by(|left, right| {
        left.1
            .total_cmp(&right.1)
            .then_with(|| plan_text(&left.0).cmp(&plan_text(&right.0)))
    });
    let mut seen = std::collections::HashSet::new();
    result.retain(|(moras, _)| {
        seen.insert(
            moras
                .iter()
                .map(|mora| (mora.text.clone(), mora.phone_range.clone(), mora.nucleus_id))
                .collect::<Vec<_>>(),
        )
    });
    result.truncate(v3_max_candidates_per_syllable());
    result
}

fn vowel_choices_v3(
    syllable: &Syllable,
    all_phones: &[Phone],
    spelling_ranges: &[Option<std::ops::Range<usize>>],
    spelling: &str,
    profile: PronunciationProfile,
) -> Vec<VowelChoice> {
    let phone = syllable.nucleus.symbol.as_str();
    let stress = syllable.nucleus.stress;
    let single = |vowel, rule| VowelChoice {
        parts: vec![VowelPart {
            vowel,
            display: None,
            role: MoraRole::Nucleus,
        }],
        cost: 0.0,
        rule,
    };
    let reduced = |vowel, rule| VowelChoice {
        parts: vec![VowelPart {
            vowel,
            display: None,
            role: MoraRole::ReducedNucleus,
        }],
        cost: 0.0,
        rule,
    };
    let length = |vowel, rule, cost| VowelChoice {
        parts: vec![
            VowelPart {
                vowel,
                display: None,
                role: MoraRole::Nucleus,
            },
            VowelPart {
                vowel,
                display: Some("ー"),
                role: MoraRole::LengthTail,
            },
        ],
        cost,
        rule,
    };
    let reduced_length = |vowel, rule, cost| VowelChoice {
        parts: vec![
            VowelPart {
                vowel,
                display: None,
                role: MoraRole::ReducedNucleus,
            },
            VowelPart {
                vowel,
                display: Some("ー"),
                role: MoraRole::LengthTail,
            },
        ],
        cost,
        rule,
    };
    let glide = |head, tail, rule, cost| VowelChoice {
        parts: vec![
            VowelPart {
                vowel: head,
                display: None,
                role: MoraRole::Nucleus,
            },
            VowelPart {
                vowel: tail,
                display: None,
                role: MoraRole::GlideTail,
            },
        ],
        cost,
        rule,
    };
    let letter = spelling_ranges
        .get(syllable.nucleus.index)
        .and_then(Option::as_ref)
        .and_then(|range| spelling.get(range.clone()))
        .map(str::to_ascii_lowercase);
    let mut choices = match phone {
        "AA" => {
            let preferred = match letter.as_deref() {
                Some("o" | "au" | "aw") => "o".to_owned(),
                Some("a") => "a".to_owned(),
                _ => v3_profile_string(profile, "aa_unknown", "a"),
            };
            let preferred = if preferred == "o" { "o" } else { "a" };
            let other = if preferred == "o" { "a" } else { "o" };
            vec![
                single(
                    preferred,
                    if preferred == "o" {
                        "vowel_AA_spelled_o"
                    } else {
                        "vowel_AA_spelled_a"
                    },
                ),
                VowelChoice {
                    cost: v3_weight("cost.alternate_vowel", 0.5),
                    ..single(other, "vowel_AA_alternative")
                },
            ]
        }
        "AE" => vec![
            single("a", "vowel_AE_fronted_a"),
            VowelChoice {
                cost: v3_weight("cost.alternate_vowel", 0.5),
                ..single("e", "vowel_AE_alternative_e")
            },
        ],
        "AH" if stress != Stress::Unstressed => vec![single("a", "vowel_AH_stressed_a")],
        "AH" => vowel_ah0_choices_v3(syllable, all_phones, spelling_ranges, spelling, reduced),
        "AO" => vec![
            length("o", "vowel_AO_long", 0.0),
            VowelChoice {
                cost: v3_weight("cost.unneeded_length", 0.6),
                ..single("o", "vowel_AO_short")
            },
        ],
        "AW" => vec![glide("a", "u", "vowel_AW_glide", 0.0)],
        "AY" => vec![glide("a", "i", "vowel_AY_glide", 0.0)],
        "EH" => vec![single("e", "vowel_EH")],
        "ER" if stress == Stress::Unstressed => {
            let word_final = syllable
                .coda
                .last()
                .map_or(syllable.nucleus.index + 1 == all_phones.len(), |last| {
                    last.index + 1 == all_phones.len()
                });
            let follows_i = all_phones
                .get(syllable.nucleus.index + 1)
                .is_some_and(|next| next.symbol == "IY");
            if !word_final && follows_i {
                let preferred = match letter.as_deref() {
                    Some("or") => "o",
                    Some("er" | "e") => "e",
                    Some("ir" | "i") => "i",
                    Some("ur" | "u") => "u",
                    _ => "a",
                };
                let mut options = vec![reduced(preferred, "vowel_ER0_before_IY_spelling")];
                if preferred != "a" {
                    options.push(VowelChoice {
                        cost: v3_weight("cost.alternate_vowel", 0.5),
                        ..reduced("a", "vowel_ER0_before_IY_a")
                    });
                }
                options
            } else if word_final {
                vec![
                    reduced_length("a", "vowel_ER0_final_length", 0.0),
                    VowelChoice {
                        cost: v3_weight("cost.alternate_vowel", 0.5),
                        ..reduced("a", "vowel_ER0_final_short")
                    },
                ]
            } else {
                vec![reduced("a", "vowel_ER0_reduced")]
            }
        }
        "ER" => vec![
            length("a", "vowel_ER_rhotic_length", 0.0),
            VowelChoice {
                cost: v3_weight("cost.alternate_vowel", 0.5),
                ..single("a", "vowel_ER_single")
            },
        ],
        "EY" => {
            let followed_by_shun = all_phones
                .get(syllable.nucleus.index + 1..syllable.nucleus.index + 4)
                .is_some_and(|phones| {
                    phones.len() == 3
                        && phones[0].symbol == "SH"
                        && phones[1].symbol == "AH"
                        && phones[1].stress == Stress::Unstressed
                        && phones[2].symbol == "N"
                });
            let (length_cost, glide_cost) =
                if profile == PronunciationProfile::Natural && followed_by_shun {
                    (0.0, 0.5)
                } else if profile == PronunciationProfile::Natural
                    && matches!(letter.as_deref(), Some("ay" | "ai" | "ey" | "ei"))
                {
                    (0.5, 0.0)
                } else {
                    (
                        v3_profile_weight(profile, "ey_length", 0.5),
                        v3_profile_weight(profile, "ey_glide", 0.0),
                    )
                };
            vec![
                length("e", "vowel_EY_length", length_cost),
                glide("e", "i", "vowel_EY_glide", glide_cost),
            ]
        }
        "IH" => vec![single("i", "vowel_IH")],
        "IY" => vec![
            length("i", "vowel_IY_length", 0.0),
            VowelChoice {
                cost: v3_weight("cost.unneeded_length", 0.6),
                ..single("i", "vowel_IY_short")
            },
        ],
        "OW" => {
            let length_cost = v3_profile_weight(profile, "ow_length", 0.0);
            let glide_cost = v3_profile_weight(profile, "ow_glide", 0.5);
            vec![
                length("o", "vowel_OW_length", length_cost),
                glide("o", "u", "vowel_OW_glide", glide_cost),
            ]
        }
        "OY" => vec![glide("o", "i", "vowel_OY_glide", 0.0)],
        "UH" => vec![
            single("u", "vowel_UH"),
            VowelChoice {
                cost: v3_weight("cost.alternate_vowel", 0.5),
                ..single("o", "vowel_UH_alternative_o")
            },
        ],
        "UW" => vec![
            length("u", "vowel_UW_length", 0.0),
            VowelChoice {
                cost: v3_weight("cost.unneeded_length", 0.6),
                ..single("u", "vowel_UW_short")
            },
        ],
        _ => Vec::new(),
    };
    for choice in &mut choices {
        if phone == "AA" {
            continue;
        }
        if let Some(first) = choice.parts.first_mut()
            && first.role != MoraRole::ReducedNucleus
        {
            choice.cost += v3_vowel_distance(phone, first.vowel);
        }
    }
    choices.sort_by(|left, right| {
        left.cost
            .total_cmp(&right.cost)
            .then_with(|| left.rule.cmp(right.rule))
    });
    choices
}

fn vowel_ah0_choices_v3(
    syllable: &Syllable,
    all_phones: &[Phone],
    spelling_ranges: &[Option<std::ops::Range<usize>>],
    spelling: &str,
    reduced: impl Fn(&'static str, &'static str) -> VowelChoice,
) -> Vec<VowelChoice> {
    let onset = syllable
        .onset
        .last()
        .map(|phone| phone.symbol.as_str())
        .unwrap_or("");
    let coda = syllable
        .coda
        .iter()
        .map(|phone| phone.symbol.as_str())
        .collect::<Vec<_>>();
    let word_final = syllable
        .coda
        .last()
        .map_or(syllable.nucleus.index + 1 == all_phones.len(), |last| {
            last.index + 1 == all_phones.len()
        });
    let previous_phone = syllable
        .nucleus
        .index
        .checked_sub(1)
        .and_then(|index| all_phones.get(index));
    let contextual = if word_final
        && coda.as_slice() == ["N", "T"]
        && previous_phone.is_some_and(|phone| phone.symbol == "AY")
    {
        Some(("a", "e", "ah0_ay_nt_final"))
    } else if word_final && onset == "JH" && coda.as_slice() == ["N"] {
        Some(("i", "a", "ah0_jh_n_final"))
    } else if word_final && onset == "SH" && coda.as_slice() == ["N"] {
        Some(("o", "a", "ah0_sh_n_final"))
    } else if word_final && matches!(onset, "ZH" | "CH") && coda.as_slice() == ["N"] {
        Some(("o", "a", "ah0_affricate_n_final"))
    } else if word_final && onset == "SH" && coda.as_slice() == ["L"] {
        Some(("a", "o", "ah0_sh_l_final"))
    } else if word_final && onset == "JH" && coda.as_slice() == ["L"] {
        Some(("a", "u", "ah0_jh_l_final"))
    } else if word_final && matches!(onset, "B" | "P" | "F" | "V") && coda.as_slice() == ["L"] {
        Some(("u", "a", "ah0_labial_l_final"))
    } else if word_final && onset == "Z" && coda.as_slice() == ["M"] {
        Some(("u", "a", "ah0_z_m_final"))
    } else if word_final && onset == "S" && coda.as_slice() == ["M"] {
        Some(("u", "a", "ah0_s_m_final"))
    } else if word_final && matches!(onset, "T" | "D") && coda.as_slice() == ["N"] {
        Some(("o", "a", "ah0_alveolar_n_final"))
    } else {
        None
    };
    let mut choices = Vec::new();
    if let Some((primary, alternate, rule)) = contextual {
        choices.push(reduced(primary, rule));
        choices.push(VowelChoice {
            cost: v3_weight("cost.weak_context_alternative", 0.5),
            ..reduced(alternate, "ah0_context_alternative")
        });
    }
    let grapheme = spelling_ranges
        .get(syllable.nucleus.index)
        .and_then(Option::as_ref)
        .and_then(|range| spelling.get(range.clone()))
        .map(str::to_ascii_lowercase);
    let spelling_vowels: &[&str] = match grapheme.as_deref() {
        Some("e") | Some("ea") => &["e", "i", "a"],
        Some("i") | Some("y") => &["i", "a"],
        Some("o") => &["o", "a"],
        Some("u") => &["u", "a"],
        Some("a") => &["a", "u"],
        _ => &[],
    };
    for (index, vowel) in spelling_vowels.iter().enumerate() {
        if !choices.iter().any(|choice| choice.parts[0].vowel == *vowel) {
            choices.push(VowelChoice {
                cost: if contextual.is_some() {
                    0.60 + index as f32 * 0.10
                } else {
                    index as f32 * 0.15
                },
                ..reduced(vowel, "ah0_spelling_hint")
            });
        }
    }
    if !choices.iter().any(|choice| choice.parts[0].vowel == "a") {
        choices.push(VowelChoice {
            cost: if contextual.is_some() { 0.7 } else { 0.6 },
            ..reduced("a", "ah0_short_a_fallback")
        });
    }
    if choices.is_empty() {
        choices.push(reduced("a", "ah0_short_a_fallback"));
    }
    choices
}

fn onset_candidates_v3(
    syllable: &Syllable,
    vowel: &str,
    all_phones: &[Phone],
    spelling_ranges: &[Option<std::ops::Range<usize>>],
    spelling: &str,
    profile: PronunciationProfile,
) -> Vec<(
    Vec<MoraPlan>,
    String,
    f32,
    String,
    Option<std::ops::Range<usize>>,
)> {
    if syllable.onset.is_empty() {
        return vec![(
            Vec::new(),
            String::new(),
            0.0,
            "onset_vowel".to_owned(),
            None,
        )];
    }
    let last_index = syllable.onset.len() - 1;
    let last = &syllable.onset[last_index];
    let keys = if profile == PronunciationProfile::Natural
        && matches!(syllable.nucleus.symbol.as_str(), "IH" | "IY")
    {
        match last.symbol.as_str() {
            "S" => vec![
                (
                    "sh".to_owned(),
                    v3_weight("cost.natural_sh_for_front_sibilant", 0.0),
                ),
                (
                    "s".to_owned(),
                    v3_weight("cost.natural_s_for_front_sibilant", 0.5),
                ),
            ],
            "Z" => vec![
                (
                    "j".to_owned(),
                    v3_weight("cost.natural_j_for_front_voiced_sibilant", 0.0),
                ),
                (
                    "z".to_owned(),
                    v3_weight("cost.natural_z_for_front_voiced_sibilant", 0.5),
                ),
            ],
            _ => consonant_keys_v3(last, profile),
        }
    } else {
        consonant_keys_v3(last, profile)
    };
    let mut output = Vec::new();
    for (key, key_cost) in keys.iter().take(2) {
        let mut prefix = onset_prefix_v3(syllable, &syllable.onset[..last_index], profile);
        if last.symbol == "NG" {
            prefix.push(make_special(
                "ン",
                "N",
                MoraRole::SpecialNasal,
                Some(syllable.id),
                syllable.id,
                &syllable.nucleus.symbol,
                "onset_ng_nasal_before_g",
                last.index..last.index + 1,
            ));
        }
        let prefix_cost = onset_prefix_cost_v3(&prefix);
        let attached = key.clone();
        if attached.is_empty() || legal_core_cv_v3(&attached, vowel).is_none() {
            prefix.push(make_plan(
                standalone_v3(last, profile),
                MoraRole::InsertedOnset,
                Stress::Unknown,
                Some(syllable.id),
                syllable.id,
                &syllable.nucleus.symbol,
                &format!("onset_epenthesis_{}", last.symbol),
                last.index..last.index + 1,
            ));
            output.push((
                prefix,
                String::new(),
                key_cost + prefix_cost + v3_weight("cost.epenthetic_vowel", 0.7),
                format!("onset_epenthesis_{}", last.symbol),
                Some(last.index..syllable.nucleus.index + 1),
            ));
        } else {
            let range_start = last.index;
            let plain_cost = if syllable.nucleus.symbol == "AE"
                && vowel == "a"
                && syllable.onset.len() == 1
                && matches!(last.symbol.as_str(), "K" | "G")
            {
                v3_profile_weight(profile, "ae_plain_velar", 0.8)
            } else {
                *key_cost
            };
            output.push((
                prefix,
                attached,
                plain_cost + prefix_cost,
                format!("onset_{}", last.symbol),
                Some(range_start..syllable.nucleus.index + 1),
            ));
        }
    }
    if let Some((merged, source_range)) = if syllable.nucleus.symbol == "AE"
        && vowel == "a"
        && syllable.onset.len() == 1
        && matches!(last.symbol.as_str(), "K" | "G")
    {
        Some((
            if last.symbol == "K" { "ky" } else { "gy" },
            last.index..last.index + 1,
        ))
    } else if syllable.onset.len() >= 2 {
        merged_onset_v3(syllable, vowel)
    } else {
        None
    } {
        let prefix_phones = if syllable.onset.len() == 1 {
            &[][..]
        } else {
            &syllable.onset[..last_index - 1]
        };
        let prefix = onset_prefix_v3(syllable, prefix_phones, profile);
        let prefix_cost = onset_prefix_cost_v3(&prefix);
        let is_ae_velar_fusion = syllable.nucleus.symbol == "AE"
            && if syllable.onset.len() == 1 {
                matches!(last.symbol.as_str(), "K" | "G")
            } else {
                matches!(syllable.onset[last_index - 1].symbol.as_str(), "K" | "G")
            };
        let fusion_cost = if is_ae_velar_fusion {
            v3_profile_weight(profile, "ae_velar_fusion", 0.1)
        } else {
            v3_weight("cost.legal_fusion", 0.1)
        };
        output.push((
            prefix,
            merged.to_owned(),
            fusion_cost + prefix_cost,
            "onset_legal_fusion".to_owned(),
            Some(source_range.start..syllable.nucleus.index + 1),
        ));
    }
    if let Some(first) = syllable.onset.first()
        && let Some(previous) = first
            .index
            .checked_sub(1)
            .and_then(|index| all_phones.get(index))
        && is_short_stressed_vowel(previous)
        && has_double_consonant_spelling(first, spelling_ranges, spelling)
    {
        let unneeded_cost = v3_weight("cost.closure_unneeded", 1.5);
        let base_candidates = output.clone();
        for candidate in &mut output {
            candidate.2 += unneeded_cost;
        }
        let closure_cost = if matches!(first.symbol.as_str(), "B" | "D" | "G" | "V" | "Z") {
            v3_weight("cost.closure_voiced", 0.6)
        } else {
            v3_weight("cost.closure_voiceless", 0.1)
        };
        let mut closure_variants = base_candidates
            .iter()
            .map(|(prefix, attached, cost, rule, range)| {
                let mut prefix = prefix.clone();
                prefix.insert(
                    0,
                    make_special(
                        "ッ",
                        "cl",
                        MoraRole::SpecialClosure,
                        None,
                        syllable.id,
                        &syllable.nucleus.symbol,
                        &format!("onset_spelled_geminate_{}", first.symbol),
                        first.index..first.index + 1,
                    ),
                );
                (
                    prefix,
                    attached.clone(),
                    cost + closure_cost,
                    format!("onset_spelled_geminate_{}_{}", first.symbol, rule),
                    range.clone(),
                )
            })
            .collect::<Vec<_>>();
        output.append(&mut closure_variants);
    }
    output.sort_by(|left, right| {
        left.2
            .total_cmp(&right.2)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.3.cmp(&right.3))
    });
    output
}

fn onset_prefix_v3(
    syllable: &Syllable,
    prefix_phones: &[Phone],
    profile: PronunciationProfile,
) -> Vec<MoraPlan> {
    prefix_phones
        .iter()
        .flat_map(|phone| match phone.symbol.as_str() {
            "N" => vec![make_special(
                "ン",
                "N",
                MoraRole::SpecialNasal,
                Some(syllable.id),
                syllable.id,
                &syllable.nucleus.symbol,
                "onset_nasal",
                phone.index..phone.index + 1,
            )],
            "NG" => vec![
                make_special(
                    "ン",
                    "N",
                    MoraRole::SpecialNasal,
                    Some(syllable.id),
                    syllable.id,
                    &syllable.nucleus.symbol,
                    "onset_ng_nasal",
                    phone.index..phone.index + 1,
                ),
                make_plan(
                    "グ",
                    MoraRole::InsertedCluster,
                    Stress::Unknown,
                    Some(syllable.id),
                    syllable.id,
                    &syllable.nucleus.symbol,
                    "onset_ng_g",
                    phone.index..phone.index + 1,
                ),
            ],
            _ => vec![make_plan(
                standalone_v3(phone, profile),
                MoraRole::InsertedOnset,
                Stress::Unknown,
                Some(syllable.id),
                syllable.id,
                &syllable.nucleus.symbol,
                &format!("onset_cluster_{}", phone.symbol),
                phone.index..phone.index + 1,
            )],
        })
        .collect()
}

fn onset_prefix_cost_v3(prefix: &[MoraPlan]) -> f32 {
    prefix
        .iter()
        .filter(|mora| {
            matches!(
                mora.role,
                MoraRole::InsertedCluster | MoraRole::InsertedOnset | MoraRole::InsertedCoda
            )
        })
        .count() as f32
        * v3_weight("cost.epenthetic_vowel", 0.7)
}

fn is_short_stressed_vowel(phone: &Phone) -> bool {
    matches!(
        phone.symbol.as_str(),
        "AA" | "AE" | "AH" | "EH" | "IH" | "UH"
    ) && matches!(phone.stress, Stress::Primary | Stress::Secondary)
}

fn has_double_consonant_spelling(
    phone: &Phone,
    spelling_ranges: &[Option<std::ops::Range<usize>>],
    spelling: &str,
) -> bool {
    let Some(range) = spelling_ranges.get(phone.index).and_then(Option::as_ref) else {
        return false;
    };
    let Some(grapheme) = spelling.get(range.clone()) else {
        return false;
    };
    if grapheme.len() != 2 {
        return false;
    }
    let mut characters = grapheme
        .chars()
        .map(|character| character.to_ascii_lowercase());
    let Some(first) = characters.next() else {
        return false;
    };
    if characters.next() != Some(first) {
        return false;
    }
    matches!(
        (phone.symbol.as_str(), first),
        ("B", 'b')
            | ("D", 'd')
            | ("F", 'f')
            | ("G", 'g')
            | ("JH", 'g')
            | ("K", 'c' | 'k')
            | ("P", 'p')
            | ("S", 's')
            | ("T", 't')
            | ("V", 'v')
            | ("Z", 'z')
    )
}

fn merged_onset_v3(
    syllable: &Syllable,
    vowel: &str,
) -> Option<(&'static str, std::ops::Range<usize>)> {
    let onset = &syllable.onset;
    let len = onset.len();
    let left = onset[len - 2].symbol.as_str();
    let right = onset[len - 1].symbol.as_str();
    let merged = match (left, right) {
        ("K", "W") => "kw",
        ("G", "W") => "gw",
        ("K", "Y") => "ky",
        ("G", "Y") => "gy",
        ("P", "Y") => "py",
        ("B", "Y") => "by",
        ("M", "Y") => "my",
        ("N", "Y") => "ny",
        ("R" | "L", "Y") => "ry",
        ("H" | "HH", "Y") => "hy",
        ("T", "Y") => "ty",
        ("D", "Y") => "dy",
        ("K", "AE") => "ky",
        ("G", "AE") => "gy",
        _ => return None,
    };
    if legal_core_cv_v3(merged, vowel).is_none() {
        return None;
    }
    Some((merged, onset[len - 2].index..onset[len - 1].index + 1))
}

fn coda_paths_v3(
    syllable: &Syllable,
    all_phones: &[Phone],
    profile: PronunciationProfile,
) -> Vec<(Vec<MoraPlan>, f32)> {
    let mut paths = vec![(Vec::<MoraPlan>::new(), 0.0_f32)];
    for (index, phone) in syllable.coda.iter().enumerate() {
        let role = if phone.index + 1 == all_phones.len() {
            MoraRole::InsertedFinal
        } else {
            MoraRole::InsertedCoda
        };
        let next = all_phones
            .get(phone.index + 1)
            .map(|phone| phone.symbol.as_str())
            .unwrap_or("");
        let mut options = match phone.symbol.as_str() {
            "N" => vec![(
                vec![make_special(
                    "ン",
                    "N",
                    MoraRole::SpecialNasal,
                    Some(syllable.id),
                    syllable.id,
                    &syllable.nucleus.symbol,
                    "coda_n",
                    phone.index..phone.index + 1,
                )],
                0.0,
            )],
            "NG" if next.is_empty() => vec![
                (
                    vec![make_special(
                        "ン",
                        "N",
                        MoraRole::SpecialNasal,
                        Some(syllable.id),
                        syllable.id,
                        &syllable.nucleus.symbol,
                        "coda_ng_nasal_alternative",
                        phone.index..phone.index + 1,
                    )],
                    v3_weight("cost.ng_final_nasal", 0.5),
                ),
                (
                    vec![
                        make_special(
                            "ン",
                            "N",
                            MoraRole::SpecialNasal,
                            Some(syllable.id),
                            syllable.id,
                            &syllable.nucleus.symbol,
                            "coda_ng_final",
                            phone.index..phone.index + 1,
                        ),
                        make_plan(
                            "グ",
                            role,
                            Stress::Unknown,
                            Some(syllable.id),
                            syllable.id,
                            &syllable.nucleus.symbol,
                            "coda_ng_final_g",
                            phone.index..phone.index + 1,
                        ),
                    ],
                    v3_weight("cost.ng_final_cluster", 0.0),
                ),
            ],
            "NG" => vec![(
                vec![make_special(
                    "ン",
                    "N",
                    MoraRole::SpecialNasal,
                    Some(syllable.id),
                    syllable.id,
                    &syllable.nucleus.symbol,
                    "coda_ng_before_consonant",
                    phone.index..phone.index + 1,
                )],
                0.0,
            )],
            "M" => {
                let use_nasal = matches!(next, "P" | "B");
                let primary = if use_nasal { "ン" } else { "ム" };
                let alternate = if use_nasal { "ム" } else { "ン" };
                vec![
                    (
                        vec![v3_coda_mora(
                            primary,
                            syllable,
                            phone,
                            role,
                            "coda_m_primary",
                        )],
                        0.0,
                    ),
                    (
                        vec![v3_coda_mora(
                            alternate,
                            syllable,
                            phone,
                            role,
                            "coda_m_alternative",
                        )],
                        v3_weight("cost.alternate_vowel", 0.5),
                    ),
                ]
            }
            "R" => {
                let long = make_special(
                    "ー",
                    v3_anchor_vowel(&syllable.nucleus.symbol),
                    MoraRole::LengthTail,
                    Some(syllable.id),
                    syllable.id,
                    &syllable.nucleus.symbol,
                    "coda_r_length",
                    phone.index..phone.index + 1,
                );
                let vocalized = make_plan(
                    "ル",
                    role,
                    Stress::Unknown,
                    Some(syllable.id),
                    syllable.id,
                    &syllable.nucleus.symbol,
                    "coda_r_vocalized",
                    phone.index..phone.index + 1,
                );
                let mut choices = vec![(vec![long], 0.0), (vec![vocalized], 0.5)];
                if matches!(syllable.nucleus.symbol.as_str(), "EH" | "IH" | "UH") {
                    choices.push((
                        vec![make_plan(
                            "ア",
                            MoraRole::LengthTail,
                            Stress::Unknown,
                            Some(syllable.id),
                            syllable.id,
                            &syllable.nucleus.symbol,
                            "coda_r_vowel_sequence",
                            phone.index..phone.index + 1,
                        )],
                        0.25,
                    ));
                }
                choices
            }
            _ => consonant_keys_v3(phone, profile)
                .into_iter()
                .map(|(key, cost)| {
                    let text = standalone_v3_for_key(phone, &key, profile);
                    (
                        vec![make_plan(
                            text,
                            role,
                            Stress::Unknown,
                            Some(syllable.id),
                            syllable.id,
                            &syllable.nucleus.symbol,
                            &format!("coda_{}", phone.symbol),
                            phone.index..phone.index + 1,
                        )],
                        cost + v3_weight("cost.epenthetic_vowel", 0.7),
                    )
                })
                .collect(),
        };
        if v3_closure_eligible(syllable, phone, index, all_phones) {
            let closure_cost = v3_coda_closure_cost(phone, &syllable.nucleus);
            for (moras, cost) in &mut options {
                moras.insert(
                    0,
                    make_special(
                        "ッ",
                        "cl",
                        MoraRole::SpecialClosure,
                        None,
                        syllable.id,
                        &syllable.nucleus.symbol,
                        &format!("coda_closure_{}", phone.symbol),
                        phone.index..phone.index + 1,
                    ),
                );
                *cost += closure_cost;
            }
            options.push((
                vec![v3_coda_default(phone, syllable, role, profile)],
                v3_weight("cost.closure_unneeded", 1.5),
            ));
        }
        let mut expanded = Vec::new();
        for (prefix, prefix_cost) in &paths {
            for (suffix, suffix_cost) in &options {
                let mut moras = prefix.clone();
                moras.extend(suffix.iter().cloned());
                expanded.push((moras, prefix_cost + suffix_cost));
            }
        }
        expanded.sort_by(|left, right| {
            left.1
                .total_cmp(&right.1)
                .then_with(|| plan_text(&left.0).cmp(&plan_text(&right.0)))
        });
        expanded.truncate(v3_max_candidates_per_syllable());
        paths = expanded;
    }
    paths
}

fn v3_coda_mora(
    text: &str,
    syllable: &Syllable,
    phone: &Phone,
    role: MoraRole,
    rule: &str,
) -> MoraPlan {
    if text == "ン" {
        make_special(
            "ン",
            "N",
            MoraRole::SpecialNasal,
            Some(syllable.id),
            syllable.id,
            &syllable.nucleus.symbol,
            rule,
            phone.index..phone.index + 1,
        )
    } else {
        make_plan(
            text,
            role,
            Stress::Unknown,
            Some(syllable.id),
            syllable.id,
            &syllable.nucleus.symbol,
            rule,
            phone.index..phone.index + 1,
        )
    }
}

fn v3_coda_default(
    phone: &Phone,
    syllable: &Syllable,
    role: MoraRole,
    profile: PronunciationProfile,
) -> MoraPlan {
    let keys = consonant_keys_v3(phone, profile);
    let key = keys.first().map(|(key, _)| key.as_str()).unwrap_or("");
    make_plan(
        standalone_v3_for_key(phone, key, profile),
        role,
        Stress::Unknown,
        Some(syllable.id),
        syllable.id,
        &syllable.nucleus.symbol,
        &format!("coda_{}_without_closure", phone.symbol),
        phone.index..phone.index + 1,
    )
}

fn v3_closure_eligible(
    syllable: &Syllable,
    phone: &Phone,
    index: usize,
    all_phones: &[Phone],
) -> bool {
    let short_vowel = matches!(
        syllable.nucleus.symbol.as_str(),
        "AE" | "EH" | "IH" | "AA" | "AH" | "UH"
    );
    let stress_allows = matches!(
        syllable.nucleus.stress,
        Stress::Primary | Stress::Secondary | Stress::Unstressed
    );
    let next_coda = syllable
        .coda
        .get(index + 1)
        .map(|next| next.symbol.as_str());
    let follows_nasal = index > 0
        && syllable
            .coda
            .get(index - 1)
            .is_some_and(|previous| matches!(previous.symbol.as_str(), "N" | "M" | "NG"));
    let coda_is_single = syllable.coda.len() == 1;
    let ks_cluster = syllable.coda.len() == 2
        && index == 0
        && phone.symbol == "K"
        && matches!(next_coda, Some("S" | "Z"));
    let coda_continues_into_next_onset = syllable.coda.len() == 1
        && all_phones.get(phone.index + 1).is_some_and(|next| {
            matches!(
                next.symbol.as_str(),
                "P" | "T" | "K" | "B" | "D" | "G" | "CH" | "JH"
            )
        });
    let position_allows = if ks_cluster {
        true
    } else if coda_is_single {
        matches!(
            phone.symbol.as_str(),
            "P" | "T" | "K" | "CH" | "SH" | "S" | "F" | "B" | "D" | "G" | "JH" | "V" | "Z"
        )
    } else {
        false
    };
    short_vowel
        && stress_allows
        && position_allows
        && !follows_nasal
        && (!coda_continues_into_next_onset || ks_cluster)
}

fn v3_coda_closure_cost(phone: &Phone, nucleus: &Phone) -> f32 {
    if nucleus.stress == Stress::Unstressed || nucleus.stress == Stress::Unknown {
        if nucleus.symbol == "AH" {
            v3_weight("cost.closure_ah0", 0.7)
        } else {
            v3_weight("cost.closure_unstressed", 0.4)
        }
    } else if matches!(phone.symbol.as_str(), "B" | "D" | "G" | "JH" | "V" | "Z") {
        v3_weight("cost.closure_voiced", 0.6)
    } else {
        v3_weight("cost.closure_voiceless", 0.1)
    }
}

fn consonant_keys_v3(phone: &Phone, profile: PronunciationProfile) -> Vec<(String, f32)> {
    match phone.symbol.as_str() {
        "V" => match profile {
            PronunciationProfile::Natural => vec![
                ("b".to_owned(), v3_weight("cost.natural_v_voice", 0.0)),
                ("v".to_owned(), v3_weight("cost.natural_b_for_v", 0.2)),
            ],
            PronunciationProfile::Phonetic => vec![
                ("v".to_owned(), v3_weight("cost.phonetic_v_voice", 0.0)),
                ("b".to_owned(), v3_weight("cost.phonetic_b_for_v", 1.0)),
            ],
        },
        "DH" => vec![("z".to_owned(), 0.0), ("d".to_owned(), 0.4)],
        "TH" => vec![("s".to_owned(), 0.0), ("t".to_owned(), 0.6)],
        "L" | "R" => vec![("r".to_owned(), 0.0)],
        "NG" => vec![("g".to_owned(), 0.0)],
        "ZH" => vec![("j".to_owned(), 0.0)],
        "B" => vec![("b".to_owned(), 0.0)],
        "CH" => vec![("ch".to_owned(), 0.0)],
        "D" => vec![("d".to_owned(), 0.0)],
        "F" => vec![("f".to_owned(), 0.0)],
        "G" => vec![("g".to_owned(), 0.0)],
        "HH" => vec![("h".to_owned(), 0.0)],
        "JH" => vec![("j".to_owned(), 0.0)],
        "K" => vec![("k".to_owned(), 0.0)],
        "M" => vec![("m".to_owned(), 0.0)],
        "N" => vec![("n".to_owned(), 0.0)],
        "P" => vec![("p".to_owned(), 0.0)],
        "S" => vec![("s".to_owned(), 0.0)],
        "SH" => vec![("sh".to_owned(), 0.0)],
        "T" => vec![("t".to_owned(), 0.0)],
        "W" => vec![("w".to_owned(), 0.0)],
        "Y" => vec![("y".to_owned(), 0.0)],
        "Z" => vec![("z".to_owned(), 0.0)],
        _ => Vec::new(),
    }
}

fn standalone_v3(phone: &Phone, profile: PronunciationProfile) -> &'static str {
    let keys = consonant_keys_v3(phone, profile);
    let key = keys.first().map(|(key, _)| key.as_str()).unwrap_or("");
    standalone_v3_for_key(phone, key, profile)
}

fn standalone_v3_for_key(phone: &Phone, key: &str, profile: PronunciationProfile) -> &'static str {
    match (phone.symbol.as_str(), profile) {
        ("ZH", _) => "ジュ",
        ("V", PronunciationProfile::Natural) if key == "b" => "ブ",
        ("V", PronunciationProfile::Phonetic) if key == "v" => "ヴ",
        _ => standalone_kana(key).unwrap_or("ウ"),
    }
}

fn v3_vowel_distance(source: &str, target: &str) -> f32 {
    let source = match source {
        "AA" | "AE" | "AH" | "AO" | "AW" | "AY" | "ER" => (1_i32, 1_i32),
        "EH" | "EY" => (2, 0),
        "IH" | "IY" => (3, 0),
        "UH" | "UW" => (3, 2),
        "OW" | "OY" => (2, 2),
        _ => (2, 1),
    };
    let target = match target {
        "a" => (1_i32, 0_i32),
        "e" => (2, 0),
        "i" => (3, 0),
        "o" => (2, 2),
        "u" => (3, 2),
        _ => return 0.0,
    };
    let place = ((source.0 - target.0).abs() as f32) * 0.1;
    let backness = ((source.1 - target.1).abs() as f32) * 0.08;
    place + backness
}

fn v3_anchor_vowel(phone: &str) -> &'static str {
    match phone {
        "EH" | "EY" => "e",
        "IH" | "IY" => "i",
        "AO" | "OW" | "OY" => "o",
        "UH" | "UW" => "u",
        _ => "a",
    }
}

fn align_spelling_to_phones(
    spelling: &str,
    phones: &[Phone],
) -> Vec<Option<std::ops::Range<usize>>> {
    let letters = spelling
        .char_indices()
        .filter(|(_, character)| character.is_ascii_alphabetic())
        .map(|(start, character)| {
            (
                character.to_ascii_lowercase(),
                start..start + character.len_utf8(),
            )
        })
        .collect::<Vec<_>>();
    let mut ranges = vec![None; phones.len()];
    if letters.is_empty() || letters.len() > 256 {
        return ranges;
    }
    #[derive(Clone)]
    struct Back {
        previous: (usize, usize),
        letter_end: usize,
        phone_end: usize,
    }
    let mut costs = vec![vec![f32::INFINITY; phones.len() + 1]; letters.len() + 1];
    let mut back = vec![vec![None::<Back>; phones.len() + 1]; letters.len() + 1];
    costs[0][0] = 0.0;
    for letter_index in 0..=letters.len() {
        for phone_index in 0..=phones.len() {
            let base = costs[letter_index][phone_index];
            if !base.is_finite() {
                continue;
            }
            if letter_index < letters.len() {
                let next = base + 0.75;
                if next < costs[letter_index + 1][phone_index] {
                    costs[letter_index + 1][phone_index] = next;
                    back[letter_index + 1][phone_index] = Some(Back {
                        previous: (letter_index, phone_index),
                        letter_end: letter_index + 1,
                        phone_end: phone_index,
                    });
                }
            }
            if phone_index == phones.len() {
                continue;
            }
            for letter_end in (letter_index + 1)..=(letter_index + 4).min(letters.len()) {
                let chunk = letters[letter_index..letter_end]
                    .iter()
                    .map(|(character, _)| *character)
                    .collect::<String>();
                for phone_end in (phone_index + 1)..=(phone_index + 3).min(phones.len()) {
                    let Some(match_cost) =
                        grapheme_phone_cost(&chunk, &phones[phone_index..phone_end])
                    else {
                        continue;
                    };
                    let next = base + match_cost;
                    if next < costs[letter_end][phone_end] {
                        costs[letter_end][phone_end] = next;
                        back[letter_end][phone_end] = Some(Back {
                            previous: (letter_index, phone_index),
                            letter_end,
                            phone_end,
                        });
                    }
                }
            }
        }
    }
    if !costs[letters.len()][phones.len()].is_finite() {
        return ranges;
    }
    let (mut letter_index, mut phone_index) = (letters.len(), phones.len());
    while letter_index > 0 || phone_index > 0 {
        let Some(step) = back[letter_index][phone_index].clone() else {
            return vec![None; phones.len()];
        };
        let (previous_letter, previous_phone) = step.previous;
        if step.phone_end > previous_phone {
            let start = letters[previous_letter].1.start;
            let end = letters[step.letter_end - 1].1.end;
            for range in ranges.iter_mut().take(step.phone_end).skip(previous_phone) {
                *range = Some(start..end);
            }
        }
        (letter_index, phone_index) = (previous_letter, previous_phone);
    }
    ranges
}

fn grapheme_phone_cost(grapheme: &str, phones: &[Phone]) -> Option<f32> {
    let names = phones
        .iter()
        .map(|phone| phone.symbol.as_str())
        .collect::<Vec<_>>();
    match (grapheme, names.as_slice()) {
        ("x", ["K", "S"]) | ("x", ["G", "Z"]) => Some(0.0),
        ("qu", ["K", "W"]) => Some(0.0),
        ("u", ["Y", "UW"]) | ("ew", ["Y", "UW"]) => Some(0.0),
        ("nk", ["NG", "K"]) => Some(0.0),
        ("tion", ["SH", "AH", "N"]) => Some(0.0),
        ("sion", ["ZH", "AH", "N"]) => Some(0.1),
        ("sion", ["SH", "AH", "N"]) => Some(0.3),
        (_, [phone]) => grapheme_to_phone_cost(grapheme, phone),
        _ => None,
    }
}

fn grapheme_to_phone_cost(grapheme: &str, phone: &str) -> Option<f32> {
    let vowel_patterns: &[&str] = match phone {
        "AA" => &["a", "o", "ah", "au", "aw"],
        "AE" => &["a"],
        "AH" => &["a", "e", "i", "o", "u", "y"],
        "AO" => &["o", "aw", "au"],
        "AW" => &["ow", "ou"],
        "AY" => &["i", "y", "igh", "ie"],
        "EH" => &["e", "ea"],
        "ER" => &["er", "ir", "ur", "or", "ar", "ear"],
        "EY" => &["a", "ai", "ay", "ei", "ey"],
        "IH" => &["i", "y"],
        "IY" => &["e", "ee", "ea", "ie", "y"],
        "OW" => &["o", "oa", "ow", "oe"],
        "OY" => &["oi", "oy"],
        "UH" => &["u", "oo"],
        "UW" => &["u", "oo", "ew", "ue", "ou"],
        _ => &[],
    };
    if vowel_patterns.contains(&grapheme) {
        return Some(if grapheme.len() == 1 { 0.0 } else { 0.05 });
    }
    let consonant_match = match phone {
        "B" => matches!(grapheme, "b" | "bb"),
        "CH" => matches!(grapheme, "ch" | "tch"),
        "D" => matches!(grapheme, "d" | "dd"),
        "DH" => matches!(grapheme, "th"),
        "F" => matches!(grapheme, "f" | "ff" | "ph"),
        "G" => matches!(grapheme, "g" | "gg"),
        "HH" => matches!(grapheme, "h" | "wh"),
        "JH" => matches!(grapheme, "j" | "g" | "dg"),
        "K" => matches!(grapheme, "k" | "c" | "ck" | "ch" | "que"),
        "L" => matches!(grapheme, "l" | "ll"),
        "M" => matches!(grapheme, "m" | "mm"),
        "N" => matches!(grapheme, "n" | "nn"),
        "NG" => matches!(grapheme, "ng" | "n"),
        "P" => matches!(grapheme, "p" | "pp"),
        "R" => matches!(grapheme, "r" | "rr" | "wr"),
        "S" => matches!(grapheme, "s" | "ss" | "c"),
        "SH" => matches!(grapheme, "sh" | "ti" | "ci"),
        "T" => matches!(grapheme, "t" | "tt"),
        "TH" => matches!(grapheme, "th"),
        "V" => matches!(grapheme, "v"),
        "W" => matches!(grapheme, "w" | "wh"),
        "Y" => matches!(grapheme, "y"),
        "Z" => matches!(grapheme, "z" | "s" | "zz"),
        "ZH" => matches!(grapheme, "s" | "g"),
        _ => false,
    };
    consonant_match.then_some(if grapheme.len() == 1 { 0.0 } else { 0.05 })
}

fn v3_profile_name(profile: PronunciationProfile) -> &'static str {
    profile.as_str()
}

fn v3_weight(path: &str, fallback: f32) -> f32 {
    static CONFIG: OnceLock<toml::Value> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        toml::from_str(V3_WEIGHTS).expect("NaturalV3 phonetic weights must be valid TOML")
    });
    path.split('.')
        .try_fold(config, |value, key| value.get(key))
        .and_then(toml::Value::as_float)
        .map(|value| value as f32)
        .unwrap_or(fallback)
}

fn v3_profile_weight(profile: PronunciationProfile, path: &str, fallback: f32) -> f32 {
    v3_weight(
        &format!("profile.{}.{}", v3_profile_name(profile), path),
        fallback,
    )
}

fn v3_profile_string(profile: PronunciationProfile, path: &str, fallback: &str) -> String {
    static CONFIG: OnceLock<toml::Value> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        toml::from_str(V3_WEIGHTS).expect("NaturalV3 phonetic weights must be valid TOML")
    });
    config
        .get("profile")
        .and_then(|value| value.get(v3_profile_name(profile)))
        .and_then(|value| value.get(path))
        .and_then(toml::Value::as_str)
        .unwrap_or(fallback)
        .to_owned()
}

fn v3_normal_top_k() -> usize {
    v3_integer("candidate.normal_top_k", 4).clamp(1, 16)
}

fn v3_candidate_limit(requested: usize) -> usize {
    requested.min(v3_integer("candidate.evaluation_top_k", 16).clamp(1, 32))
}

fn v3_max_candidates_per_syllable() -> usize {
    v3_integer("candidate.max_candidates_per_syllable", 32).clamp(1, 64)
}

fn v3_integer(path: &str, fallback: usize) -> usize {
    static CONFIG: OnceLock<toml::Value> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        toml::from_str(V3_WEIGHTS).expect("NaturalV3 phonetic weights must be valid TOML")
    });
    path.split('.')
        .try_fold(config, |value, key| value.get(key))
        .and_then(toml::Value::as_integer)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(fallback)
}

fn syllabify(phones: &[Phone]) -> Option<Vec<Syllable>> {
    syllabify_with_ng_onset(phones, false)
}

fn syllabify_v3(phones: &[Phone]) -> Option<Vec<Syllable>> {
    syllabify_with_ng_onset(phones, true)
}

fn syllabify_with_ng_onset(phones: &[Phone], allow_ng_onset: bool) -> Option<Vec<Syllable>> {
    let nuclei = phones
        .iter()
        .enumerate()
        .filter_map(|(index, phone)| is_vowel(&phone.symbol).then_some(index))
        .collect::<Vec<_>>();
    if nuclei.is_empty() {
        return None;
    }
    let mut syllables = Vec::with_capacity(nuclei.len());
    for (id, &nucleus_index) in nuclei.iter().enumerate() {
        let onset_start = if id == 0 {
            0
        } else {
            let previous = nuclei[id - 1];
            let cluster = &phones[previous + 1..nucleus_index];
            nucleus_index - max_legal_onset(cluster, allow_ng_onset)
        };
        let coda_end = nuclei.get(id + 1).map_or(phones.len(), |next| {
            let cluster = &phones[nucleus_index + 1..*next];
            *next - max_legal_onset(cluster, allow_ng_onset)
        });
        if onset_start > nucleus_index || coda_end < nucleus_index + 1 {
            return None;
        }
        syllables.push(Syllable {
            id,
            onset: phones[onset_start..nucleus_index].to_vec(),
            nucleus: phones[nucleus_index].clone(),
            coda: phones[nucleus_index + 1..coda_end].to_vec(),
        });
    }
    Some(syllables)
}

fn max_legal_onset(cluster: &[Phone], allow_ng_onset: bool) -> usize {
    if cluster.is_empty() {
        return 0;
    }
    let symbols = cluster
        .iter()
        .map(|phone| phone.symbol.as_str())
        .collect::<Vec<_>>();
    if symbols.len() >= 3 {
        let tail = &symbols[symbols.len() - 3..];
        if matches!(
            tail,
            ["S", "P", "R"]
                | ["S", "P", "L"]
                | ["S", "T", "R"]
                | ["S", "K", "R"]
                | ["S", "K", "W"]
                | ["S", "K", "L"]
        ) {
            return 3;
        }
    }
    if symbols.len() >= 2 {
        let tail = &symbols[symbols.len() - 2..];
        if matches!(
            tail,
            ["K", "W"]
                | ["G", "W"]
                | ["K", "Y"]
                | ["G", "Y"]
                | ["P", "Y"]
                | ["B", "Y"]
                | ["M", "Y"]
                | ["N", "Y"]
                | ["R", "Y"]
                | ["L", "Y"]
                | ["T", "Y"]
                | ["D", "Y"]
                | ["H", "Y"]
                | ["HH", "Y"]
                | ["F", "R"]
                | ["F", "L"]
                | ["TH", "R"]
                | ["S", "P"]
                | ["S", "T"]
                | ["S", "K"]
                | ["S", "M"]
                | ["S", "N"]
                | ["S", "L"]
                | ["S", "W"]
                | ["P", "R"]
                | ["P", "L"]
                | ["B", "L"]
                | ["T", "R"]
                | ["T", "L"]
                | ["K", "R"]
                | ["K", "L"]
                | ["B", "R"]
                | ["G", "R"]
                | ["G", "L"]
                | ["D", "R"]
                | ["D", "L"]
        ) {
            return 2;
        }
    }
    usize::from(allow_ng_onset || symbols.last() != Some(&"NG"))
}

fn syllable_candidates(syllable: &Syllable, all_phones: &[Phone]) -> Vec<(Vec<MoraPlan>, f32)> {
    let mut result = Vec::new();
    for vowel_choice in vowel_choices(syllable) {
        let Some(first_part) = vowel_choice.parts.first() else {
            continue;
        };
        let (prefix, attached, onset_cost, onset_rule, onset_range) =
            onset_mapping(syllable, first_part.vowel);
        let first_text = if attached.is_empty() {
            vowel_text(first_part.vowel).to_owned()
        } else if let Some(text) = legal_core_cv(&attached, first_part.vowel) {
            text.to_owned()
        } else {
            vowel_text(first_part.vowel).to_owned()
        };
        let Some((consonant, vowel)) = legal_core_mora(&first_text) else {
            continue;
        };
        let mut moras = prefix;
        let mut nucleus_range =
            onset_range.unwrap_or(syllable.nucleus.index..syllable.nucleus.index + 1);
        nucleus_range.start = nucleus_range.start.min(syllable.nucleus.index);
        nucleus_range.end = nucleus_range.end.max(syllable.nucleus.index + 1);
        moras.push(MoraPlan {
            text: first_text,
            consonant,
            vowel: Some(vowel),
            role: MoraRole::Nucleus,
            stress: syllable.nucleus.stress,
            nucleus_id: Some(syllable.id),
            syllable_id: syllable.id,
            nucleus_phone: Some(syllable.nucleus.symbol.clone()),
            rule_id: format!("{onset_rule}_{}", vowel_choice.rule),
            phone_range: Some(nucleus_range),
        });
        let mut anchor_vowel = vowel;
        for (tail_index, part) in vowel_choice.parts.iter().enumerate().skip(1) {
            let is_length_mark = part.display == Some("ー");
            let text = part.display.unwrap_or_else(|| vowel_text(part.vowel));
            let (consonant, mapped_vowel) = if is_length_mark {
                (None, anchor_vowel)
            } else if let Some(mapping) = legal_core_mora(text) {
                mapping
            } else {
                continue;
            };
            anchor_vowel = mapped_vowel;
            moras.push(MoraPlan {
                text: text.to_owned(),
                consonant,
                vowel: Some(mapped_vowel),
                role: part.role,
                stress: Stress::Unknown,
                nucleus_id: Some(syllable.id),
                syllable_id: syllable.id,
                nucleus_phone: Some(syllable.nucleus.symbol.clone()),
                rule_id: format!("{}_tail_{tail_index}", vowel_choice.rule),
                phone_range: Some(syllable.nucleus.index..syllable.nucleus.index + 1),
            });
        }

        let mut onset_variants = vec![(moras.clone(), onset_cost)];
        if syllable.nucleus.symbol == "AE"
            && first_part.vowel == "a"
            && syllable.onset.len() == 1
            && matches!(syllable.onset[0].symbol.as_str(), "K" | "G")
        {
            let merged = if syllable.onset[0].symbol == "K" {
                "ky"
            } else {
                "gy"
            };
            if let Some(text) = legal_core_cv(merged, "a")
                && let Some((consonant, vowel)) = legal_core_mora(text)
                && let Some(nucleus) = moras.iter().position(|mora| mora.role == MoraRole::Nucleus)
            {
                let mut alternative = moras.clone();
                alternative[nucleus].text = text.to_owned();
                alternative[nucleus].consonant = consonant;
                alternative[nucleus].vowel = Some(vowel);
                alternative[nucleus].rule_id =
                    format!("onset_velar_ae_{}", syllable.onset[0].symbol);
                onset_variants.push((alternative, onset_cost + rank_step()));
            }
        }
        let coda_candidates = coda_paths(syllable, all_phones, first_part.vowel);
        for (onset_variant, variant_cost) in onset_variants {
            for (coda, coda_cost) in &coda_candidates {
                let mut complete = onset_variant.clone();
                complete.extend(coda.iter().cloned());
                result.push((complete, vowel_choice.cost + variant_cost + coda_cost));
            }
        }
    }
    result.sort_by(|left, right| {
        left.1
            .total_cmp(&right.1)
            .then_with(|| plan_text(&left.0).cmp(&plan_text(&right.0)))
    });
    let mut seen = std::collections::HashSet::new();
    result.retain(|(moras, _)| {
        seen.insert(
            moras
                .iter()
                .map(|mora| (mora.text.clone(), mora.phone_range.clone(), mora.nucleus_id))
                .collect::<Vec<_>>(),
        )
    });
    result.truncate(max_candidates_per_syllable());
    result
}

fn onset_mapping(
    syllable: &Syllable,
    vowel: &str,
) -> (
    Vec<MoraPlan>,
    String,
    f32,
    String,
    Option<std::ops::Range<usize>>,
) {
    if syllable.onset.is_empty() {
        return (
            Vec::new(),
            String::new(),
            0.0,
            "onset_vowel".to_owned(),
            None,
        );
    }
    let mut consumed_start = syllable.onset.len() - 1;
    let last_keys = consonant_keys(&syllable.onset[consumed_start]);
    let (mut attached, mut attached_cost) = last_keys
        .first()
        .map(|(key, cost)| (key.clone(), *cost))
        .unwrap_or_default();
    let mut rule = format!("onset_{}", syllable.onset[consumed_start].symbol);
    if syllable.onset.len() >= 2
        && let Some((merged, _)) = merged_onset(
            &syllable.onset[..syllable.onset.len() - 1],
            syllable.onset.last().expect("onset is non-empty"),
            vowel,
        )
    {
        attached = merged.to_owned();
        let previous_cost = consonant_keys(&syllable.onset[consumed_start - 1])
            .first()
            .map(|(_, cost)| *cost)
            .unwrap_or(0.0);
        attached_cost = previous_cost + last_keys.first().map(|(_, cost)| *cost).unwrap_or(0.0);
        consumed_start -= 1;
        rule = "onset_fusion".to_owned();
    }

    let mut moras = Vec::new();
    let mut cost = attached_cost;
    for phone in &syllable.onset[..consumed_start] {
        if matches!(phone.symbol.as_str(), "N" | "NG") {
            moras.push(make_special(
                "ン",
                "N",
                MoraRole::SpecialNasal,
                Some(syllable.id),
                syllable.id,
                &syllable.nucleus.symbol,
                "ng_onset_nasal",
                phone.index..phone.index + 1,
            ));
        } else {
            let keys = consonant_keys(phone);
            let key = keys.first().map(|(key, _)| key.as_str()).unwrap_or("");
            let text = standalone_for_phone(phone, key);
            moras.push(make_plan(
                text,
                MoraRole::InsertedOnset,
                Stress::Unknown,
                Some(syllable.id),
                syllable.id,
                &syllable.nucleus.symbol,
                &format!("onset_cluster_{}", phone.symbol),
                phone.index..phone.index + 1,
            ));
            cost += insertion_cost() + keys.first().map(|(_, cost)| *cost).unwrap_or(0.0);
        }
    }
    let attached_phone = &syllable.onset[consumed_start];
    let onset_range = Some(attached_phone.index..syllable.nucleus.index + 1);
    if attached_phone.symbol == "NG" {
        moras.push(make_special(
            "ン",
            "N",
            MoraRole::SpecialNasal,
            Some(syllable.id),
            syllable.id,
            &syllable.nucleus.symbol,
            "ng_onset_nasal",
            attached_phone.index..attached_phone.index + 1,
        ));
    }
    if attached.is_empty() || legal_core_cv(&attached, vowel).is_none() {
        let keys = consonant_keys(attached_phone);
        let key = keys.first().map(|(key, _)| key.as_str()).unwrap_or("");
        let text = standalone_for_phone(attached_phone, key);
        moras.push(make_plan(
            text,
            MoraRole::InsertedOnset,
            Stress::Unknown,
            Some(syllable.id),
            syllable.id,
            &syllable.nucleus.symbol,
            &format!("onset_epenthesis_{}", attached_phone.symbol),
            attached_phone.index..attached_phone.index + 1,
        ));
        cost += insertion_cost() + keys.first().map(|(_, cost)| *cost).unwrap_or(0.0);
        attached.clear();
        rule = "onset_epenthesis".to_owned();
    }
    (moras, attached, cost, rule, onset_range)
}

fn merged_onset(onset: &[Phone], last: &Phone, vowel: &str) -> Option<(&'static str, usize)> {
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
        ("H" | "HH", "Y") => "hy",
        ("T", "Y") => "ty",
        ("D", "Y") => "dy",
        _ => return None,
    };
    legal_core_cv(merged, vowel).map(|_| (merged, 2))
}

fn coda_paths(
    syllable: &Syllable,
    all_phones: &[Phone],
    nucleus_vowel: &'static str,
) -> Vec<(Vec<MoraPlan>, f32)> {
    let phone_count = all_phones.len();
    let mut paths = vec![(Vec::<MoraPlan>::new(), 0.0_f32)];
    for (index, phone) in syllable.coda.iter().enumerate() {
        let role = if phone.index + 1 == phone_count {
            MoraRole::InsertedFinal
        } else {
            MoraRole::InsertedCoda
        };
        let next_phone = all_phones
            .get(phone.index + 1)
            .map(|phone| phone.symbol.as_str())
            .unwrap_or("");
        let mut options: Vec<(Vec<MoraPlan>, f32)> = match phone.symbol.as_str() {
            "N" | "NG" => {
                let nasal = make_special(
                    "ン",
                    "N",
                    MoraRole::SpecialNasal,
                    Some(syllable.id),
                    syllable.id,
                    &syllable.nucleus.symbol,
                    "coda_nasal",
                    phone.index..phone.index + 1,
                );
                let place_cost = if phone.symbol == "NG" {
                    weight("features.place_difference", 0.5)
                } else {
                    0.0
                };
                let mut nasal_only = vec![(vec![nasal.clone()], place_cost)];
                if phone.symbol == "NG" && next_phone.is_empty() {
                    nasal_only.push((
                        vec![
                            nasal,
                            make_plan(
                                "グ",
                                role,
                                Stress::Unknown,
                                Some(syllable.id),
                                syllable.id,
                                &syllable.nucleus.symbol,
                                "coda_ng_n_gu_alternative",
                                phone.index..phone.index + 1,
                            ),
                        ],
                        place_cost + insertion_cost() + rank_step(),
                    ));
                }
                nasal_only
            }
            "R" => vec![
                (
                    vec![make_special(
                        "ー",
                        nucleus_vowel,
                        MoraRole::LengthTail,
                        Some(syllable.id),
                        syllable.id,
                        &syllable.nucleus.symbol,
                        "coda_r_length",
                        phone.index..phone.index + 1,
                    )],
                    weight("features.rhotacism_loss", 0.3),
                ),
                (
                    vec![make_plan(
                        "ル",
                        role,
                        Stress::Unknown,
                        Some(syllable.id),
                        syllable.id,
                        &syllable.nucleus.symbol,
                        "coda_r_vocalized",
                        phone.index..phone.index + 1,
                    )],
                    rank_step(),
                ),
            ],
            "M" => {
                let nasal_first = matches!(next_phone, "P" | "B" | "M");
                let (first, alternate) = if nasal_first {
                    ("ン", "ム")
                } else {
                    ("ム", "ン")
                };
                let first_mora = if first == "ン" {
                    make_special(
                        "ン",
                        "N",
                        MoraRole::SpecialNasal,
                        Some(syllable.id),
                        syllable.id,
                        &syllable.nucleus.symbol,
                        "coda_m_to_n",
                        phone.index..phone.index + 1,
                    )
                } else {
                    make_plan(
                        "ム",
                        role,
                        Stress::Unknown,
                        Some(syllable.id),
                        syllable.id,
                        &syllable.nucleus.symbol,
                        "coda_m_to_mu",
                        phone.index..phone.index + 1,
                    )
                };
                let alternate_mora = if alternate == "ン" {
                    make_special(
                        "ン",
                        "N",
                        MoraRole::SpecialNasal,
                        Some(syllable.id),
                        syllable.id,
                        &syllable.nucleus.symbol,
                        "coda_m_alternative",
                        phone.index..phone.index + 1,
                    )
                } else {
                    make_plan(
                        "ム",
                        role,
                        Stress::Unknown,
                        Some(syllable.id),
                        syllable.id,
                        &syllable.nucleus.symbol,
                        "coda_m_alternative",
                        phone.index..phone.index + 1,
                    )
                };
                let place_loss = weight("features.place_difference", 0.5);
                vec![
                    (
                        vec![first_mora],
                        if first == "ン" { place_loss } else { 0.0 },
                    ),
                    (
                        vec![alternate_mora],
                        rank_step() + if alternate == "ン" { place_loss } else { 0.0 },
                    ),
                ]
            }
            "DH" | "TH" | "V" => {
                let keys = consonant_keys(phone);
                keys.into_iter()
                    .map(|(key, cost)| {
                        let text = standalone_for_phone(phone, &key);
                        let mora = make_plan(
                            text,
                            role,
                            Stress::Unknown,
                            Some(syllable.id),
                            syllable.id,
                            &syllable.nucleus.symbol,
                            &format!("coda_{}", phone.symbol),
                            phone.index..phone.index + 1,
                        );
                        (vec![mora], cost + insertion_cost())
                    })
                    .collect()
            }
            _ => {
                let keys = consonant_keys(phone);
                let (key, mapping_cost) = keys
                    .first()
                    .map(|(key, cost)| (key.as_str(), *cost))
                    .unwrap_or(("", 0.0));
                let text = standalone_for_phone(phone, key);
                vec![(
                    vec![make_plan(
                        text,
                        role,
                        Stress::Unknown,
                        Some(syllable.id),
                        syllable.id,
                        &syllable.nucleus.symbol,
                        &format!("coda_{}", phone.symbol),
                        phone.index..phone.index + 1,
                    )],
                    insertion_cost() + mapping_cost,
                )]
            }
        };
        let short_stressed_stop = index + 1 == syllable.coda.len()
            && syllable.coda.len() == 1
            && matches!(phone.symbol.as_str(), "P" | "T" | "K" | "CH")
            && matches!(
                syllable.nucleus.symbol.as_str(),
                "AE" | "EH" | "IH" | "AH" | "UH" | "AA"
            )
            && matches!(syllable.nucleus.stress, Stress::Primary | Stress::Secondary);
        if short_stressed_stop {
            for (moras, cost) in &mut options {
                moras.insert(
                    0,
                    make_special(
                        "ッ",
                        "cl",
                        MoraRole::SpecialClosure,
                        None,
                        syllable.id,
                        &syllable.nucleus.symbol,
                        "coda_closure_approximation",
                        phone.index..phone.index + 1,
                    ),
                );
                *cost += weight("features.closure_mora", 0.35);
            }
        }
        let mut expanded = Vec::new();
        for (prefix, prefix_cost) in &paths {
            for (suffix, suffix_cost) in &options {
                let mut moras = prefix.clone();
                moras.extend(suffix.iter().cloned());
                expanded.push((moras, prefix_cost + suffix_cost));
            }
        }
        expanded.sort_by(|left, right| {
            left.1
                .total_cmp(&right.1)
                .then_with(|| plan_text(&left.0).cmp(&plan_text(&right.0)))
        });
        expanded.truncate(max_candidates_per_syllable());
        paths = expanded;
    }
    paths
}

fn consonant_keys(phone: &Phone) -> Vec<(String, f32)> {
    let keys: &[(&str, f32)] = match phone.symbol.as_str() {
        "B" => &[("b", 0.0)],
        "CH" => &[("ch", 0.0)],
        "D" => &[("d", 0.0)],
        "DH" => &[
            ("z", 0.0),
            ("d", weight("features.voicing_difference", 1.0)),
        ],
        "F" => &[("f", 0.0), ("h", weight("features.manner_difference", 1.2))],
        "G" => &[("g", 0.0)],
        "HH" => &[("h", 0.0)],
        "JH" => &[("j", 0.0)],
        "K" => &[("k", 0.0)],
        "L" | "R" => &[("r", 0.0)],
        "M" => &[("m", 0.0)],
        "N" => &[("n", 0.0)],
        "NG" => &[("g", 0.0)],
        "P" => &[("p", 0.0)],
        "S" => &[("s", 0.0)],
        "SH" => &[("sh", 0.0)],
        "T" => &[("t", 0.0)],
        "TH" => &[("s", 0.0), ("t", weight("features.manner_difference", 1.2))],
        "V" => &[
            ("v", 0.0),
            ("b", weight("features.voicing_difference", 1.0)),
        ],
        "W" => &[("w", 0.0)],
        "Y" => &[("y", 0.0)],
        "Z" => &[("z", 0.0)],
        "ZH" => &[("j", 0.0)],
        _ => &[],
    };
    keys.iter()
        .map(|(key, cost)| {
            (
                (*key).to_owned(),
                *cost + consonant_feature_cost(&phone.symbol, key),
            )
        })
        .collect()
}

fn standalone_for_phone(phone: &Phone, consonant: &str) -> &'static str {
    match phone.symbol.as_str() {
        "ZH" => "ジュ",
        _ => standalone_kana(consonant).unwrap_or("ウ"),
    }
}

fn consonant_feature_cost(source: &str, target: &str) -> f32 {
    let source = match source {
        "B" => ("stop", "bilabial", true),
        "P" => ("stop", "bilabial", false),
        "M" => ("nasal", "bilabial", true),
        "F" => ("fricative", "labiodental", false),
        "V" => ("fricative", "labiodental", true),
        "TH" => ("fricative", "dental", false),
        "DH" => ("fricative", "dental", true),
        "T" => ("stop", "alveolar", false),
        "D" => ("stop", "alveolar", true),
        "S" => ("fricative", "alveolar", false),
        "Z" => ("fricative", "alveolar", true),
        "N" => ("nasal", "alveolar", true),
        "L" | "R" => ("approximant", "alveolar", true),
        "SH" => ("fricative", "postalveolar", false),
        "ZH" => ("fricative", "postalveolar", true),
        "CH" => ("affricate", "postalveolar", false),
        "JH" => ("affricate", "postalveolar", true),
        "K" => ("stop", "velar", false),
        "G" => ("stop", "velar", true),
        "NG" => ("nasal", "velar", true),
        "HH" => ("fricative", "glottal", false),
        "W" => ("approximant", "labiovelar", true),
        "Y" => ("approximant", "palatal", true),
        _ => return 0.0,
    };
    let target = match target {
        "b" => ("stop", "bilabial", true),
        "p" => ("stop", "bilabial", false),
        "m" => ("nasal", "bilabial", true),
        "f" => ("fricative", "labiodental", false),
        "v" => ("fricative", "labiodental", true),
        "t" => ("stop", "alveolar", false),
        "d" => ("stop", "alveolar", true),
        "s" => ("fricative", "alveolar", false),
        "z" => ("fricative", "alveolar", true),
        "n" => ("nasal", "alveolar", true),
        "r" => ("approximant", "alveolar", true),
        "sh" => ("fricative", "postalveolar", false),
        "ch" => ("affricate", "postalveolar", false),
        "j" => ("affricate", "postalveolar", true),
        "k" => ("stop", "velar", false),
        "g" => ("stop", "velar", true),
        "h" => ("fricative", "glottal", false),
        "w" => ("approximant", "labiovelar", true),
        "y" => ("approximant", "palatal", true),
        "kw" | "ky" => ("stop", "velar", false),
        "gw" | "gy" => ("stop", "velar", true),
        _ => return 0.0,
    };
    let manner = (source.0 != target.0) as u8 as f32 * weight("features.manner_difference", 1.2);
    let place = (source.1 != target.1) as u8 as f32 * weight("features.place_difference", 0.5);
    let voicing = (source.2 != target.2) as u8 as f32 * weight("features.voicing_difference", 1.0);
    manner + place + voicing
}

fn vowel_choices(syllable: &Syllable) -> Vec<VowelChoice> {
    let phone = syllable.nucleus.symbol.as_str();
    let stress = syllable.nucleus.stress;
    let single = |vowel, rule| VowelChoice {
        parts: vec![VowelPart {
            vowel,
            display: None,
            role: MoraRole::Nucleus,
        }],
        cost: 0.0,
        rule,
    };
    let length = |vowel, rule| VowelChoice {
        parts: vec![
            VowelPart {
                vowel,
                display: None,
                role: MoraRole::Nucleus,
            },
            VowelPart {
                vowel,
                display: Some("ー"),
                role: MoraRole::LengthTail,
            },
        ],
        cost: weight("features.long_mora", 0.15),
        rule,
    };
    let glide = |head, tail, rule| VowelChoice {
        parts: vec![
            VowelPart {
                vowel: head,
                display: None,
                role: MoraRole::Nucleus,
            },
            VowelPart {
                vowel: tail,
                display: None,
                role: MoraRole::GlideTail,
            },
        ],
        cost: 0.0,
        rule,
    };
    let mut choices = match phone {
        "AA" => vec![single("a", "vowel_AA")],
        "AE" => vec![
            single("a", "vowel_AE"),
            VowelChoice {
                cost: rank_step(),
                ..single("e", "vowel_AE_alternative")
            },
        ],
        "AH" if stress != Stress::Unstressed => vec![single("a", "vowel_AH_stressed")],
        "AH" => weak_ah0_choices(syllable),
        "AO" => vec![single("o", "vowel_AO"), length("o", "vowel_AO_length")],
        "AW" => vec![
            glide("a", "u", "vowel_AW_glide"),
            VowelChoice {
                cost: weight("features.diphthong_monophthongization", 0.80),
                ..length("a", "vowel_AW_monophthong")
            },
        ],
        "AY" => vec![
            glide("a", "i", "vowel_AY_glide"),
            VowelChoice {
                cost: weight("features.diphthong_monophthongization", 0.80),
                ..length("a", "vowel_AY_monophthong")
            },
        ],
        "EH" => vec![single("e", "vowel_EH")],
        "ER" if stress == Stress::Unstressed => vec![
            single("a", "vowel_ER0_a"),
            VowelChoice {
                cost: rank_step(),
                ..single("u", "vowel_ER0_u")
            },
        ],
        "ER" => vec![
            length("a", "vowel_ER_rhotic_length"),
            VowelChoice {
                cost: rank_step(),
                ..single("a", "vowel_ER_single")
            },
        ],
        "EY" => vec![
            length("e", "vowel_EY_length"),
            VowelChoice {
                cost: rank_step(),
                ..glide("e", "i", "vowel_EY_glide")
            },
        ],
        "IH" => vec![single("i", "vowel_IH")],
        "IY" if stress == Stress::Unstressed => vec![
            single("i", "vowel_IY0"),
            VowelChoice {
                cost: rank_step(),
                ..length("i", "vowel_IY_length")
            },
        ],
        "IY" => vec![length("i", "vowel_IY_length")],
        "OW" => vec![
            length("o", "vowel_OW_length"),
            VowelChoice {
                cost: rank_step(),
                ..glide("o", "u", "vowel_OW_glide")
            },
            VowelChoice {
                cost: rank_step() * 2.0 + weight("features.diphthong_monophthongization", 0.80),
                ..single("o", "vowel_OW_single")
            },
        ],
        "OY" => vec![
            glide("o", "i", "vowel_OY_glide"),
            VowelChoice {
                cost: weight("features.diphthong_monophthongization", 0.80),
                ..length("o", "vowel_OY_monophthong")
            },
        ],
        "UH" => vec![single("u", "vowel_UH")],
        "UW" if stress == Stress::Unstressed => vec![
            single("u", "vowel_UW0"),
            VowelChoice {
                cost: rank_step(),
                ..length("u", "vowel_UW_length")
            },
        ],
        "UW" => vec![length("u", "vowel_UW_length")],
        _ => Vec::new(),
    };
    for choice in &mut choices {
        if phone != "AH"
            && let Some(first) = choice.parts.first()
        {
            choice.cost += vowel_distance(phone, first.vowel);
        }
    }
    choices
}

fn weak_ah0_choices(syllable: &Syllable) -> Vec<VowelChoice> {
    let onset = syllable
        .onset
        .last()
        .map(|phone| phone.symbol.as_str())
        .unwrap_or("");
    let coda = syllable
        .coda
        .first()
        .map(|phone| phone.symbol.as_str())
        .unwrap_or("");
    let (primary, alternatives, rule) = if onset == "JH" && coda == "N" {
        ("i", &["a"][..], "ah0_jh_n")
    } else if matches!(onset, "SH" | "ZH") && coda == "N" {
        ("o", &["a", "i"][..], "ah0_sibilant_n")
    } else if matches!(onset, "B" | "P" | "F" | "V") && coda == "L" {
        ("u", &["a"][..], "ah0_labial_l")
    } else if coda == "L" {
        ("u", &["a", "e"][..], "ah0_before_l")
    } else if matches!(coda, "N" | "M") {
        ("a", &["u", "i"][..], "ah0_before_nasal")
    } else if syllable.onset.is_empty() && syllable.coda.is_empty() {
        ("a", &["e", "u"][..], "ah0_open")
    } else {
        ("a", &["u", "i", "e", "o"][..], "ah0_general")
    };
    let mut choices = vec![VowelChoice {
        parts: vec![VowelPart {
            vowel: primary,
            display: None,
            role: MoraRole::Nucleus,
        }],
        cost: 0.0,
        rule,
    }];
    for (index, vowel) in alternatives.iter().enumerate() {
        choices.push(VowelChoice {
            parts: vec![VowelPart {
                vowel,
                display: None,
                role: MoraRole::Nucleus,
            }],
            cost: weight("features.weak_vowel_context", 0.45) * (index as f32 + 1.0),
            rule: "ah0_context_alternative",
        });
    }
    choices
}

fn vowel_distance(source: &str, target: &str) -> f32 {
    let source = match source {
        "AA" | "AE" | "AH" | "AO" | "AW" | "AY" | "ER" => (1_i32, 1_i32, false),
        "EH" | "EY" => (2, 0, false),
        "IH" | "IY" => (3, 0, false),
        "UH" | "UW" => (3, 2, true),
        "OW" | "OY" => (2, 2, true),
        _ => (2, 1, false),
    };
    let target = match target {
        "a" => (1_i32, 0_i32, false),
        "e" => (2, 0, false),
        "i" => (3, 0, false),
        "o" => (2, 2, true),
        "u" => (3, 2, true),
        _ => return 0.0,
    };
    let height = (source.0 - target.0).abs() as f32 * weight("features.vowel_height_step", 0.45);
    let backness =
        (source.1 - target.1).abs() as f32 * weight("features.vowel_backness_step", 0.35);
    let rounding =
        (source.2 != target.2) as u8 as f32 * weight("features.rounding_difference", 0.2);
    height + backness + rounding
}

fn make_plan(
    text: &str,
    role: MoraRole,
    stress: Stress,
    nucleus_id: Option<usize>,
    syllable_id: usize,
    nucleus_phone: &str,
    rule_id: &str,
    phone_range: std::ops::Range<usize>,
) -> MoraPlan {
    let (consonant, vowel) = legal_core_mora(text).unwrap_or((None, "u"));
    MoraPlan {
        text: text.to_owned(),
        consonant,
        vowel: Some(vowel),
        role,
        stress,
        nucleus_id,
        syllable_id,
        nucleus_phone: nucleus_id.map(|_| nucleus_phone.to_owned()),
        rule_id: rule_id.to_owned(),
        phone_range: Some(phone_range),
    }
}

fn make_special(
    text: &str,
    vowel: &'static str,
    role: MoraRole,
    nucleus_id: Option<usize>,
    syllable_id: usize,
    nucleus_phone: &str,
    rule_id: &str,
    phone_range: std::ops::Range<usize>,
) -> MoraPlan {
    let mapped_vowel = if text == "ー" {
        vowel
    } else if text == "ン" || text == "ッ" {
        vowel
    } else {
        legal_core_mora(text)
            .map(|(_, vowel)| vowel)
            .unwrap_or(vowel)
    };
    MoraPlan {
        text: text.to_owned(),
        consonant: None,
        vowel: Some(mapped_vowel),
        role,
        stress: Stress::Unknown,
        nucleus_id,
        syllable_id,
        nucleus_phone: nucleus_id.map(|_| nucleus_phone.to_owned()),
        rule_id: rule_id.to_owned(),
        phone_range: Some(phone_range),
    }
}

fn vowel_text(vowel: &str) -> &'static str {
    match vowel {
        "a" => "ア",
        "i" => "イ",
        "u" => "ウ",
        "e" => "エ",
        "o" => "オ",
        _ => "ア",
    }
}

fn rank_step() -> f32 {
    weight("candidate.rank_step", 0.45)
}

fn insertion_cost() -> f32 {
    weight("features.inserted_vowel", 0.55)
}

fn max_paths() -> usize {
    config_integer("candidate.max_paths", 4).clamp(1, 8)
}

fn max_candidates_per_syllable() -> usize {
    config_integer("candidate.max_candidates_per_syllable", 16).clamp(1, 32)
}

fn weight(path: &str, fallback: f32) -> f32 {
    static CONFIG: OnceLock<toml::Value> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        toml::from_str(WEIGHTS).expect("NaturalV2 phonetic weights must be valid TOML")
    });
    path.split('.')
        .try_fold(config, |value, key| value.get(key))
        .and_then(toml::Value::as_float)
        .map(|value| value as f32)
        .unwrap_or(fallback)
}

fn config_integer(path: &str, fallback: usize) -> usize {
    static CONFIG: OnceLock<toml::Value> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        toml::from_str(WEIGHTS).expect("NaturalV2 phonetic weights must be valid TOML")
    });
    path.split('.')
        .try_fold(config, |value, key| value.get(key))
        .and_then(toml::Value::as_integer)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(fallback)
}

fn covers_all_phones(moras: &[MoraPlan], phone_count: usize) -> bool {
    covers_phone_range(moras, 0..phone_count)
}

fn covers_phone_range(moras: &[MoraPlan], range: std::ops::Range<usize>) -> bool {
    range.into_iter().all(|index| {
        moras.iter().any(|mora| {
            mora.phone_range
                .as_ref()
                .is_some_and(|range| range.start <= index && index < range.end)
        })
    })
}

fn symbols_for(phones: &[Phone]) -> String {
    phones
        .iter()
        .map(|phone| phone.symbol.as_str())
        .collect::<Vec<_>>()
        .join("+")
}

fn plan_text(moras: &[MoraPlan]) -> String {
    moras.iter().map(|mora| mora.text.as_str()).collect()
}

fn candidate_order(left: &Candidate, right: &Candidate) -> Ordering {
    left.cost
        .total_cmp(&right.cost)
        .then_with(|| left.tie.cmp(&right.tie))
        .then_with(|| plan_text(&left.moras).cmp(&plan_text(&right.moras)))
}

fn deduplicate(paths: &mut Vec<Candidate>) {
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| {
        seen.insert(
            path.moras
                .iter()
                .map(|mora| (mora.text.clone(), mora.phone_range.clone(), mora.nucleus_id))
                .collect::<Vec<_>>(),
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const VOWELS: &[&str] = &[
        "AA", "AE", "AH", "AO", "AW", "AY", "EH", "ER", "EY", "IH", "IY", "OW", "OY", "UH", "UW",
    ];
    const CONSONANTS: &[&str] = &[
        "B", "CH", "D", "DH", "F", "G", "HH", "JH", "K", "L", "M", "N", "NG", "P", "R", "S", "SH",
        "T", "TH", "V", "W", "Y", "Z", "ZH",
    ];

    fn map(symbols: &[&str]) -> Vec<MoraPlan> {
        map_arpabet_v2(
            &symbols
                .iter()
                .map(|symbol| (*symbol).to_owned())
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|| panic!("no legal path for {symbols:?}"))
    }

    fn map_v3(symbols: &[&str], spelling: &str, profile: PronunciationProfile) -> Vec<MoraPlan> {
        map_arpabet_v3(
            &symbols
                .iter()
                .map(|symbol| (*symbol).to_owned())
                .collect::<Vec<_>>(),
            spelling,
            profile,
        )
        .unwrap_or_else(|| panic!("no v3 legal path for {symbols:?}, spelling={spelling:?}"))
    }

    fn nucleus<'a>(plan: &'a [MoraPlan], id: usize) -> &'a MoraPlan {
        plan.iter()
            .find(|mora| {
                matches!(mora.role, MoraRole::Nucleus | MoraRole::ReducedNucleus)
                    && mora.nucleus_id == Some(id)
            })
            .unwrap_or_else(|| panic!("missing nucleus {id}: {}", plan_text(plan)))
    }

    fn assert_legal_and_covered(plan: &[MoraPlan], phone_count: usize) {
        assert!(!plan.is_empty());
        assert!(covers_all_phones(plan, phone_count));
        for mora in plan {
            assert!(
                mora.text == "ー" || legal_core_mora_v3(&mora.text).is_some(),
                "illegal CORE mora {:?} from {}",
                mora.text,
                mora.rule_id
            );
            assert!(
                mora.phone_range
                    .as_ref()
                    .is_some_and(|range| { range.start < range.end && range.end <= phone_count })
            );
        }
    }

    #[test]
    fn every_arpabet_phone_and_stress_class_has_a_legal_covered_path() {
        for vowel in VOWELS {
            for stress in ["0", "1", "2"] {
                let plan = map(&[&format!("{vowel}{stress}")]);
                assert_eq!(
                    nucleus(&plan, 0).stress,
                    match stress {
                        "0" => Stress::Unstressed,
                        "1" => Stress::Primary,
                        "2" => Stress::Secondary,
                        _ => unreachable!(),
                    }
                );
                assert_legal_and_covered(&plan, 1);
            }
        }

        for consonant in CONSONANTS {
            for sequence in [[*consonant, "AA1"], ["AA1", *consonant]] {
                let plan = map(&sequence);
                assert_legal_and_covered(&plan, sequence.len());
            }
        }
    }

    #[test]
    fn weak_ah0_rules_are_contextual_and_preserve_phone_origins() {
        let jh_n = map(&["JH", "AH0", "N"]);
        let sh_n = map(&["SH", "AH0", "N"]);
        let stressed_jh_n = map(&["JH", "AH1", "N"]);

        assert!(nucleus(&jh_n, 0).rule_id.contains("ah0_jh_n"));
        assert!(nucleus(&sh_n, 0).rule_id.contains("ah0_sibilant_n"));
        assert!(
            nucleus(&stressed_jh_n, 0)
                .rule_id
                .contains("vowel_AH_stressed")
        );
        assert_ne!(nucleus(&jh_n, 0).text, nucleus(&sh_n, 0).text);
        for plan in [&jh_n, &sh_n, &stressed_jh_n] {
            assert_legal_and_covered(plan, 3);
        }
    }

    #[test]
    fn er_length_is_distinct_from_an_onset_r_and_ng_before_stop_is_not_duplicated() {
        let er = map(&["ER1"]);
        assert!(er.iter().any(|mora| mora.role == MoraRole::LengthTail));

        let onset_r = map(&["R", "AA1"]);
        assert!(!onset_r.iter().any(|mora| mora.role == MoraRole::LengthTail));
        assert!(onset_r.iter().any(|mora| mora.rule_id.contains("onset_R")));

        for stop in ["K", "G"] {
            let plan = map(&["AA1", "NG", stop, "AH0"]);
            assert_legal_and_covered(&plan, 4);
            assert_eq!(
                plan.iter()
                    .filter(|mora| mora.rule_id == "coda_ng_n_gu_alternative")
                    .count(),
                0,
                "NG before {stop} added a duplicate velar mora"
            );
            assert_eq!(
                plan.iter()
                    .filter(|mora| {
                        mora.phone_range
                            .as_ref()
                            .is_some_and(|range| *range == (1..2))
                    })
                    .map(|mora| mora.text.as_str())
                    .filter(|text| *text == "ン")
                    .count(),
                1
            );
        }
    }

    #[test]
    fn diphthong_tails_share_the_nucleus_and_identical_phones_are_deterministic() {
        for vowel in ["AY1", "EY1", "OW1"] {
            let plan = map(&[vowel]);
            let head = nucleus(&plan, 0);
            assert!(plan.iter().any(|mora| {
                mora.nucleus_id == Some(0)
                    && mora.phone_range == Some(0..1)
                    && matches!(mora.role, MoraRole::GlideTail | MoraRole::LengthTail)
            }));
            assert_eq!(head.syllable_id, 0);
        }

        let first = map(&["S", "K", "R", "AY1", "NG", "K", "AH0"]);
        let second = map(&["S", "K", "R", "AY1", "NG", "K", "AH0"]);
        let signature = |plan: &[MoraPlan]| {
            plan.iter()
                .map(|mora| {
                    (
                        mora.text.clone(),
                        mora.role,
                        mora.stress,
                        mora.syllable_id,
                        mora.nucleus_id,
                        mora.rule_id.clone(),
                        mora.phone_range.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(signature(&first), signature(&second));
        assert_legal_and_covered(&first, 7);
    }

    #[test]
    fn invalid_and_overlong_phone_sequences_fail_within_the_input_bound() {
        assert!(map_arpabet_v2(&["not-a-phone".to_owned(), "AA1".to_owned()]).is_none());
        assert!(map_arpabet_v2(&["P".to_owned(), "T".to_owned()]).is_none());
        assert!(map_arpabet_v2(&vec!["AA1".to_owned(); 513]).is_none());

        let maximum_size = vec!["AA1".to_owned(); 512];
        let plan = map_arpabet_v2(&maximum_size).expect("512 phones remain within the bound");
        assert_legal_and_covered(&plan, maximum_size.len());
    }

    #[test]
    fn natural_v3_covers_all_arpabet_phones_for_both_profiles() {
        for profile in [
            PronunciationProfile::Natural,
            PronunciationProfile::Phonetic,
        ] {
            for vowel in VOWELS {
                for stress in ["0", "1", "2"] {
                    let plan = map_v3(&[&format!("{vowel}{stress}")], "", profile);
                    assert_legal_and_covered(&plan, 1);
                }
            }
            for consonant in CONSONANTS {
                for sequence in [[*consonant, "AA1"], ["AA1", *consonant]] {
                    let plan = map_v3(&sequence, "", profile);
                    assert_legal_and_covered(&plan, sequence.len());
                }
            }
        }
    }

    #[test]
    fn natural_v3_examples_use_context_spelling_and_profile_rules() {
        let natural = PronunciationProfile::Natural;
        let phonetic = PronunciationProfile::Phonetic;
        assert_eq!(
            plan_text(&map_v3(&["B", "AA1", "K", "S"], "box", natural)),
            "ボックス"
        );
        assert_eq!(
            plan_text(&map_v3(&["F", "AA1", "K", "S"], "fox", natural)),
            "フォックス"
        );
        assert_eq!(
            plan_text(&map_v3(&["V", "AA1", "K", "S"], "vox", natural)),
            "ボックス"
        );
        assert_eq!(
            plan_text(&map_v3(&["V", "AA1", "K", "S"], "vox", phonetic)),
            "ヴォックス"
        );
        assert_eq!(
            plan_text(&map_v3(&["B", "AA1", "K", "S"], "obax", natural)),
            "バックス"
        );
        assert_eq!(plan_text(&map_v3(&["NG", "AA1"], "nga", natural)), "ンガ");
        assert_eq!(
            plan_text(&map_v3(&["EH1", "N", "JH", "AH0", "N"], "engine", natural)),
            "エンジン"
        );
        assert_eq!(
            plan_text(&map_v3(&["W", "ER1", "L", "D"], "world", natural)),
            "ワールド"
        );
        assert!(matches!(
            plan_text(&map_v3(&["HH", "AH0", "L", "OW1"], "hello", natural)).as_str(),
            "ハロー" | "ヘロー"
        ));
        assert_eq!(
            plan_text(&map_v3(&["K", "AE1", "SH"], "cache", natural)),
            "キャッシュ"
        );
        assert_eq!(
            plan_text(&map_v3(&["L", "AY1", "T"], "light", natural)),
            "ライト"
        );
        assert_eq!(
            plan_text(&map_v3(&["K", "W", "EH1"], "kwet", natural)),
            "クェ"
        );
        assert_eq!(
            plan_text(&map_v3(&["G", "W", "AO1"], "gworn", natural)),
            "グォー"
        );
        assert_eq!(
            plan_text(&map_v3(&["K", "Y", "UW1"], "queue", natural)),
            "キュー"
        );
        assert_eq!(
            plan_text(&map_v3(
                &["S", "K", "R", "IH1", "P", "T"],
                "script",
                natural
            )),
            "スクリプト"
        );
        let contextual_examples: &[(&[&str], &str, &str)] = &[
            (&["HH", "AA1", "T"], "hot", "ホット"),
            (&["L", "AA1", "K"], "lock", "ロック"),
            (&["S", "T", "AE1", "K"], "stack", "スタック"),
            (&["M", "AE1", "CH"], "match", "マッチ"),
            (&["TH", "R", "EH1", "D"], "thread", "スレッド"),
            (
                &["F", "AH1", "NG", "K", "SH", "AH0", "N"],
                "function",
                "ファンクション",
            ),
            (&["B", "AH1", "F", "ER0"], "buffer", "バッファー"),
            (&["S", "IH1", "S", "T", "AH0", "M"], "system", "システム"),
            (&["M", "Y", "UW1", "Z", "IH0", "K"], "music", "ミュージック"),
            (
                &["K", "AH0", "M", "P", "Y", "UW1", "T", "ER0"],
                "computer",
                "コンピューター",
            ),
            (&["S", "IH1", "NG", "ER0"], "singer", "シンガー"),
        ];
        for (phones, spelling, expected) in contextual_examples {
            assert_eq!(
                plan_text(&map_v3(phones, spelling, natural)),
                *expected,
                "{spelling} ({})",
                phones.join(" ")
            );
        }
    }

    #[test]
    fn natural_v3_geminates_short_coda_clusters_without_touching_nasal_or_long_vowels() {
        let profile = PronunciationProfile::Natural;
        let box_plan = map_v3(&["B", "AA1", "K", "S"], "box", profile);
        assert!(
            box_plan
                .iter()
                .any(|mora| mora.role == MoraRole::SpecialClosure)
        );
        let script = map_v3(&["S", "K", "R", "IH1", "P", "T"], "script", profile);
        assert!(
            !script
                .iter()
                .any(|mora| mora.role == MoraRole::SpecialClosure)
        );
        let bank = map_v3(&["B", "AE1", "NG", "K"], "bank", profile);
        assert!(
            !bank
                .iter()
                .any(|mora| mora.role == MoraRole::SpecialClosure)
        );
    }

    #[test]
    fn natural_v3_top_k_is_bounded_deterministic_and_preserves_coverage() {
        let phones = ["K", "AE1", "SH"]
            .iter()
            .map(|phone| (*phone).to_owned())
            .collect::<Vec<_>>();
        let first = map_arpabet_v3_top_k(&phones, "cache", PronunciationProfile::Natural, 16);
        let second = map_arpabet_v3_top_k(&phones, "cache", PronunciationProfile::Natural, 16);
        assert!(!first.is_empty());
        assert!(first.len() <= 16);
        assert_eq!(
            first
                .iter()
                .map(|(plan, cost)| (plan_text(plan), *cost))
                .collect::<Vec<_>>(),
            second
                .iter()
                .map(|(plan, cost)| (plan_text(plan), *cost))
                .collect::<Vec<_>>()
        );
        for (plan, _) in first {
            assert_legal_and_covered(&plan, phones.len());
        }
    }

    #[test]
    fn long_mapping_candidates_split_into_bounded_ordered_routes() {
        let (consonant, vowel) = legal_core_mora("ア").expect("legal vowel mora");
        let moras = (0..8)
            .map(|index| MoraPlan {
                text: "ア".to_owned(),
                consonant,
                vowel: Some(vowel),
                role: MoraRole::Nucleus,
                stress: Stress::Unknown,
                nucleus_id: Some(index),
                syllable_id: index,
                nucleus_phone: Some("AA".to_owned()),
                rule_id: format!("test_{index}"),
                phone_range: Some(index..index + 1),
            })
            .collect::<Vec<_>>();
        let mut edges = vec![Vec::<MappingEdge>::new(); moras.len()];
        let mut next_route_id = 0;
        push_mapping_edges(
            &mut edges,
            0,
            moras.len(),
            &moras,
            2.0,
            "long_test".to_owned(),
            6,
            &mut next_route_id,
        );

        let route = edges
            .iter()
            .flatten()
            .filter(|edge| edge.route_id == Some(0))
            .collect::<Vec<_>>();
        assert_eq!(route.len(), 2);
        assert_eq!(next_route_id, 1);
        assert_eq!(route[0].source_start..route[0].source_end, 0..6);
        assert_eq!(route[1].source_start..route[1].source_end, 6..8);
        assert_eq!(route[0].cost, 2.0);
        assert_eq!(route[1].cost, 0.0);
        assert!(
            route
                .iter()
                .all(|edge| edge.source_end - edge.source_start <= 6)
        );

        let mut state = RouteState::Free;
        for edge in &route {
            state = edge.next_state(state).expect("route segments stay ordered");
        }
        assert_eq!(state, RouteState::Free);
        assert_eq!(
            route
                .iter()
                .flat_map(|edge| edge.moras.iter().map(|mora| mora.text.as_str()))
                .collect::<String>(),
            "ア".repeat(moras.len())
        );
    }
}
