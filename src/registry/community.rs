// A vote belongs to a plugin ID. Reviews, reports and the published source
// refer to one immutable package digest, even after another release ships.
use super::{Offer, Registry, valid_id};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::SystemTime};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub avatar: Option<String>,
}

impl Profile {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_id(&self.id)
                && !self.name.trim().is_empty()
                && self.name.chars().count() <= 80
                && !self.name.contains(char::is_control),
            "公開者の情報が不正です"
        );
        if let Some(hash) = &self.avatar {
            ensure!(
                self.id
                    .strip_prefix("discord-")
                    .and_then(|id| id.parse::<u64>().ok())
                    .is_some()
                    && hash.len() <= 64
                    && hash.bytes().all(|x| x.is_ascii_alphanumeric() || x == b'_'),
                "アバターが不正です"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub github: String,
    pub description: String,
    pub author: Profile,
}

impl Publication {
    pub fn validate(&self) -> Result<()> {
        self.author.validate()?;
        let path = self
            .github
            .strip_prefix("https://github.com/")
            .context("GitHub リポジトリの URL が必要です")?;
        let (owner, repo) = path
            .split_once('/')
            .context("GitHub の所有者とリポジトリ名を指定してください")?;
        ensure!(
            (1..=39).contains(&owner.len())
                && !owner.starts_with('-')
                && !owner.ends_with('-')
                && owner
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && (1..=100).contains(&repo.len())
                && !matches!(repo, "." | "..")
                && repo
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "https://github.com/所有者/リポジトリ の形式で指定してください"
        );
        ensure!(
            (1..=500).contains(&self.description.trim().chars().count())
                && self.description.chars().count() <= 500,
            "プラグインの説明を 1〜500 文字で入力してください"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Review {
    #[default]
    Pending,
    Approved,
    Rejected,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Vote {
    Good,
    Bad,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Score {
    good: u64,
    bad: u64,
}

impl Score {
    fn add(&mut self, vote: Vote) {
        match vote {
            Vote::Good => self.good += 1,
            Vote::Bad => self.bad += 1,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Stats {
    pub review: Review,
    score: Score,
    author_score: Score,
    vote: Option<Vote>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Report {
    id: u64,
    reporter: String,
    digest: String,
    reason: String,
    created: u64,
    resolved_by: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Vote { digest: String, vote: Option<Vote> },
    Report { digest: String, reason: String },
    Reports,
    Resolve { id: u64 },
    Review { digest: String, review: Review },
}

impl Action {
    pub fn admin_only(&self) -> bool {
        matches!(
            self,
            Self::Reports | Self::Resolve { .. } | Self::Review { .. }
        )
    }
}

#[derive(Deserialize, Serialize, Default)]
pub struct ResultData {
    pub reports: Vec<Report>,
    pub retry_at: Option<u64>,
    pub publisher: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub(super) struct Community {
    votes: BTreeMap<String, BTreeMap<String, Vote>>,
    reviews: BTreeMap<String, (Review, String)>,
    reports: Vec<Report>,
}

impl Community {
    pub(super) fn decorate(&self, offers: &mut [Offer], viewer: Option<&str>) {
        let mut authors = BTreeMap::<String, Score>::new();
        let mut scores = BTreeMap::new();
        for offer in offers.iter() {
            let id = &offer.listing.manifest.id;
            if let Some(votes) = self.votes.get(id) {
                scores.entry(id.clone()).or_insert_with(|| {
                    let mut score = Score::default();
                    let total = authors.entry(offer.publisher.clone()).or_default();
                    for vote in votes.values() {
                        score.add(*vote);
                        total.add(*vote);
                    }
                    score
                });
            }
        }
        for offer in offers {
            let id = &offer.listing.manifest.id;
            offer.stats = Stats {
                review: self.review(&offer.listing.digest),
                score: scores.get(id).cloned().unwrap_or_default(),
                author_score: authors.get(&offer.publisher).cloned().unwrap_or_default(),
                vote: viewer.and_then(|v| self.votes.get(id)?.get(v).copied()),
            };
        }
    }

    pub(super) fn review(&self, digest: &str) -> Review {
        self.reviews.get(digest).map(|r| r.0).unwrap_or_default()
    }

    fn apply(
        &mut self,
        actor: &str,
        action: Action,
        offers: &[Offer],
        now: u64,
    ) -> Result<ResultData> {
        let find = |digest: &str| {
            offers
                .iter()
                .find(|o| o.listing.digest == digest)
                .context("パッケージが見つかりません")
        };
        let mut data = ResultData::default();
        match action {
            Action::Vote { digest, vote } => {
                let offer = find(&digest)?;
                ensure!(
                    offer.publisher != actor,
                    "自分で公開したプラグインは評価できません"
                );
                let votes = self
                    .votes
                    .entry(offer.listing.manifest.id.clone())
                    .or_default();
                if let Some(vote) = vote {
                    votes.insert(actor.into(), vote);
                } else {
                    votes.remove(actor);
                }
            }
            Action::Report { digest, reason } => {
                find(&digest)?;
                let reason = reason.trim();
                ensure!(
                    (1..=1000).contains(&reason.chars().count()),
                    "通報理由を 1〜1,000 文字で入力してください"
                );
                if let Some(last) = self
                    .reports
                    .iter()
                    .rev()
                    .find(|r| r.reporter == actor && r.created + 3600 > now)
                {
                    data.retry_at = Some(last.created + 3600);
                    return Ok(data);
                }
                self.reports.push(Report {
                    id: self.reports.len() as u64 + 1,
                    reporter: actor.into(),
                    digest,
                    reason: reason.into(),
                    created: now,
                    resolved_by: None,
                });
            }
            Action::Reports => {
                data.reports = self
                    .reports
                    .iter()
                    .rev()
                    .filter(|r| r.resolved_by.is_none())
                    .cloned()
                    .collect()
            }
            Action::Resolve { id } => {
                let report = self
                    .reports
                    .iter_mut()
                    .find(|r| r.id == id)
                    .context("通報が見つかりません")?;
                ensure!(report.resolved_by.is_none(), "この通報は対応済みです");
                report.resolved_by = Some(actor.into());
            }
            Action::Review { digest, review } => {
                data.publisher = Some(find(&digest)?.publisher.clone());
                self.reviews.insert(digest, (review, actor.into()));
            }
        }
        Ok(data)
    }
}

impl Registry {
    pub(super) fn act(&self, actor: &str, action: Action) -> Result<ResultData> {
        ensure!(valid_id(actor), "ユーザー ID が不正です");
        let offers = self.offers.read().unwrap();
        let mut current = self.community.write().unwrap();
        let read = matches!(action, Action::Reports);
        let mut next = current.clone();
        let result = next.apply(
            actor,
            action,
            &offers,
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_secs(),
        )?;
        if !read && result.retry_at.is_none() {
            crate::storage::replace(
                &self.dir.join("community.json"),
                &serde_json::to_vec(&next)?,
            )?;
            *current = next;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn package(id: &str, version: &str, digest: &str) -> Offer {
        serde_json::from_value(json!({
            "id":id,"version":version,"digest":digest,"description":"test","commands":[],
            "publisher":"alice","fields":[],"groups":{},
            "publication":{"github":"https://github.com/alice/example","description":"example",
            "author":{"id":"alice","name":"Alice"}}
        }))
        .unwrap()
    }

    #[test]
    fn votes_follow_ids_but_reviews_follow_the_exact_release() -> Result<()> {
        let mut db = Community::default();
        let mut offers = vec![
            package("weather", "1.0.0", "a"),
            package("weather", "2.0.0", "b"),
            package("clock", "1.0.0", "c"),
        ];
        let vote = |id: &str, vote| Action::Vote {
            digest: id.into(),
            vote,
        };
        assert!(
            db.apply("alice", vote("a", Some(Vote::Good)), &offers, 0)
                .is_err()
        );
        db.apply("bob", vote("a", Some(Vote::Bad)), &offers, 0)?;
        db.apply("bob", vote("b", Some(Vote::Good)), &offers, 0)?;
        db.apply("tom", vote("c", Some(Vote::Bad)), &offers, 0)?;
        db.apply(
            "admin",
            Action::Review {
                digest: "a".into(),
                review: Review::Approved,
            },
            &offers,
            1,
        )?;
        db.decorate(&mut offers, Some("bob"));
        assert_eq!(offers[0].stats.vote, Some(Vote::Good));
        assert_eq!(offers[0].stats.review, Review::Approved);
        assert_eq!(offers[1].stats.review, Review::Pending);
        assert_eq!(offers[2].stats.author_score.good, 1);
        assert_eq!(offers[0].stats.author_score.bad, 1);
        db.apply("bob", vote("a", None), &offers, 1)?;
        db.decorate(&mut offers, None);
        assert_eq!(offers[1].stats.score.good, 0);
        assert_eq!(offers[2].stats.vote, None);
        Ok(())
    }

    #[test]
    fn resolving_or_changing_target_does_not_reset_the_report_limit() -> Result<()> {
        let mut db = Community::default();
        let offers = [package("a", "1.0.0", "a"), package("b", "1.0.0", "b")];
        let report = |id: &str, reason: &str| Action::Report {
            digest: id.into(),
            reason: reason.into(),
        };
        assert!(db.apply("bob", report("a", "   "), &offers, 1).is_err());
        db.apply("bob", report("a", "内容が違う"), &offers, 1)?;
        db.apply("admin", Action::Resolve { id: 1 }, &offers, 2)?;
        let mut db: Community = serde_json::from_slice(&serde_json::to_vec(&db)?)?;
        assert_eq!(
            db.apply("bob", report("b", "危険"), &offers, 3600)?
                .retry_at,
            Some(3601)
        );
        db.apply("bob", report("b", "危険"), &offers, 3601)?;
        let queue = db.apply("admin", Action::Reports, &offers, 3601)?.reports;
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].digest, "b");
        Ok(())
    }

    #[test]
    fn source_is_a_repository_not_a_redirect_or_an_arbitrary_web_page() {
        let mut p = package("hello", "1.0.0", "a").publication;
        assert!(p.validate().is_ok());
        for url in [
            "https://github.com.evil.test/name/project",
            "https://github.com/owner/..",
            "https://github.com/a/b?next=other",
            "http://github.com/a/b",
            "https://github.com/a/b/issues",
        ] {
            p.github = url.into();
            assert!(p.validate().is_err());
        }
    }
}
