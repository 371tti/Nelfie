// A vote belongs to a plugin ID. Reviews, reports and the published source
// refer to one immutable package digest, even after another release ships.
use super::valid_id;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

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
    pub good: u64,
    pub bad: u64,
}

impl Score {
    pub fn add(&mut self, vote: Vote) {
        match vote {
            Vote::Good => self.good += 1,
            Vote::Bad => self.bad += 1,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Stats {
    pub review: Review,
    pub score: Score,
    pub author_score: Score,
    pub vote: Option<Vote>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Report {
    pub id: u64,
    pub reporter: String,
    pub digest: String,
    pub reason: String,
    pub created: u64,
    pub resolved_by: Option<String>,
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
