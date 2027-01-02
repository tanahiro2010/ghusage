//! Type-specific event information.

use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{Actor, CheckOutcome, ReviewState};

/// Type-specific event information. All fields are optional; absent means
/// "not applicable or not observed", never zero.
///
/// An event sets only a few of these fields, so the text fields are kept in
/// groups stored outside the event and allocated only when one of their
/// fields is set. Read and set them through the methods. The serialized form
/// is one flat JSON object, the same as the cache has always stored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventMeta {
    /// Whether the commit has multiple parents.
    pub is_merge_commit: Option<bool>,
    /// Review state for review submission events.
    pub review_state: Option<ReviewState>,
    /// Result of a CI check or commit status.
    pub check_outcome: Option<CheckOutcome>,
    /// For a PR closed event: whether the close happened as part of a merge.
    pub via_merge: Option<bool>,
    /// Set on a `ReviewSubmitted` event when the review only carries replies
    /// to existing review threads (GitHub records every thread reply as a
    /// review with no body). Such reviews are not counted as submissions.
    pub thread_reply_only: Option<bool>,
    /// On a review request event, whether the requested reviewer is an
    /// account rather than a team. Unset for events cached before this field.
    pub target_is_login: Option<bool>,
    /// Set when a resync observed that the source object no longer exists.
    pub removed_observed_at: Option<Timestamp>,
    commit: Option<Box<CommitDetails>>,
    review: Option<Box<ReviewDetails>>,
    check: Option<Box<CheckDetails>>,
    change: Option<Box<ChangeDetails>>,
}

/// The commit an event refers to (commits, check runs, commit statuses).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CommitDetails {
    sha: Option<String>,
    author_date: Option<Timestamp>,
    committer: Option<Actor>,
    time_basis: Option<String>,
    message_headline: Option<String>,
}

/// The review, thread or comment an event belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ReviewDetails {
    review_id: Option<String>,
    thread_id: Option<String>,
    reply_to: Option<String>,
    edited_at: Option<Timestamp>,
}

/// The CI check an event reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CheckDetails {
    check_name: Option<String>,
    check_suite_id: Option<String>,
}

/// What a pull request timeline event changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ChangeDetails {
    target: Option<String>,
    previous_title: Option<String>,
}

impl EventMeta {
    /// Commit SHA associated with the event, when applicable.
    #[must_use]
    pub fn sha(&self) -> Option<&str> {
        self.commit.as_ref()?.sha.as_deref()
    }
    /// Commit author date (the event's `occurred_at` is the committer date).
    #[must_use]
    pub fn author_date(&self) -> Option<Timestamp> {
        self.commit.as_ref()?.author_date
    }
    /// Committer identity, when reported.
    #[must_use]
    pub fn committer(&self) -> Option<&Actor> {
        self.commit.as_ref()?.committer.as_ref()
    }
    /// For PR commits: `occurred_at` is the commit time, not when it was added.
    #[must_use]
    pub fn time_basis(&self) -> Option<&str> {
        self.commit.as_ref()?.time_basis.as_deref()
    }
    /// First line of a commit's message (commits only).
    #[must_use]
    pub fn message_headline(&self) -> Option<&str> {
        self.commit.as_ref()?.message_headline.as_deref()
    }
    /// GitHub node ID of the review.
    #[must_use]
    pub fn review_id(&self) -> Option<&str> {
        self.review.as_ref()?.review_id.as_deref()
    }
    /// GitHub node ID of the review thread.
    #[must_use]
    pub fn thread_id(&self) -> Option<&str> {
        self.review.as_ref()?.thread_id.as_deref()
    }
    /// For inline comments: the comment this replies to.
    #[must_use]
    pub fn reply_to(&self) -> Option<&str> {
        self.review.as_ref()?.reply_to.as_deref()
    }
    /// Time the source object was last edited, when reported.
    #[must_use]
    pub fn edited_at(&self) -> Option<Timestamp> {
        self.review.as_ref()?.edited_at
    }
    /// Name of a CI check.
    #[must_use]
    pub fn check_name(&self) -> Option<&str> {
        self.check.as_ref()?.check_name.as_deref()
    }
    /// GitHub node ID of the check suite.
    #[must_use]
    pub fn check_suite_id(&self) -> Option<&str> {
        self.check.as_ref()?.check_suite_id.as_deref()
    }
    /// Target of coordination events (requested reviewer, assignee, label...).
    #[must_use]
    pub fn target(&self) -> Option<&str> {
        self.change.as_ref()?.target.as_deref()
    }
    /// Pull request title before a rename event.
    #[must_use]
    pub fn previous_title(&self) -> Option<&str> {
        self.change.as_ref()?.previous_title.as_deref()
    }

    /// Sets the commit SHA.
    pub fn set_sha(&mut self, sha: Option<String>) {
        set_field(&mut self.commit, sha, |c| &mut c.sha);
    }
    /// Sets the commit author date.
    pub fn set_author_date(&mut self, author_date: Option<Timestamp>) {
        set_field(&mut self.commit, author_date, |c| &mut c.author_date);
    }
    /// Sets the committer identity.
    pub fn set_committer(&mut self, committer: Option<Actor>) {
        set_field(&mut self.commit, committer, |c| &mut c.committer);
    }
    /// Sets what `occurred_at` of a PR commit means.
    pub fn set_time_basis(&mut self, time_basis: Option<String>) {
        set_field(&mut self.commit, time_basis, |c| &mut c.time_basis);
    }
    /// Sets the first line of a commit's message.
    pub fn set_message_headline(&mut self, headline: Option<String>) {
        set_field(&mut self.commit, headline, |c| &mut c.message_headline);
    }
    /// Sets the review node ID.
    pub fn set_review_id(&mut self, review_id: Option<String>) {
        set_field(&mut self.review, review_id, |r| &mut r.review_id);
    }
    /// Sets the review thread node ID.
    pub fn set_thread_id(&mut self, thread_id: Option<String>) {
        set_field(&mut self.review, thread_id, |r| &mut r.thread_id);
    }
    /// Sets the comment an inline comment replies to.
    pub fn set_reply_to(&mut self, reply_to: Option<String>) {
        set_field(&mut self.review, reply_to, |r| &mut r.reply_to);
    }
    /// Sets the time the source object was last edited.
    pub fn set_edited_at(&mut self, edited_at: Option<Timestamp>) {
        set_field(&mut self.review, edited_at, |r| &mut r.edited_at);
    }
    /// Sets the CI check name.
    pub fn set_check_name(&mut self, check_name: Option<String>) {
        set_field(&mut self.check, check_name, |c| &mut c.check_name);
    }
    /// Sets the check suite node ID.
    pub fn set_check_suite_id(&mut self, check_suite_id: Option<String>) {
        set_field(&mut self.check, check_suite_id, |c| &mut c.check_suite_id);
    }
    /// Sets the target of a coordination event.
    pub fn set_target(&mut self, target: Option<String>) {
        set_field(&mut self.change, target, |c| &mut c.target);
    }
    /// Sets the pull request title before a rename.
    pub fn set_previous_title(&mut self, previous_title: Option<String>) {
        set_field(&mut self.change, previous_title, |c| &mut c.previous_title);
    }
}

/// Sets one field of a group, allocating the group only for a value and
/// dropping it once none of its fields is set.
fn set_field<G: Default + PartialEq, T>(
    group: &mut Option<Box<G>>,
    value: Option<T>,
    field: impl FnOnce(&mut G) -> &mut Option<T>,
) {
    if group.is_none() && value.is_none() {
        return;
    }
    let details = group.get_or_insert_with(Box::default);
    *field(details) = value;
    if **details == G::default() {
        *group = None;
    }
}

/// Boxes a group unless none of its fields is set.
fn boxed_unless_empty<G: Default + PartialEq>(details: G) -> Option<Box<G>> {
    (details != G::default()).then(|| Box::new(details))
}

/// The JSON shape of [`EventMeta`]: one flat object whose keys keep this
/// order. Caches store it, so it must not change.
#[derive(Serialize)]
struct MetaJson<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    sha: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author_date: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_merge_commit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    committer: Option<&'a Actor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_basis: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_state: Option<ReviewState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    check_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    check_outcome: Option<CheckOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    check_suite_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    via_merge: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    edited_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_reply_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed_observed_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_headline: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_is_login: Option<bool>,
}

/// [`MetaJson`] as read back; a missing key is an unset field.
#[derive(Deserialize)]
struct StoredMetaJson {
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    author_date: Option<Timestamp>,
    #[serde(default)]
    is_merge_commit: Option<bool>,
    #[serde(default)]
    committer: Option<Actor>,
    #[serde(default)]
    time_basis: Option<String>,
    #[serde(default)]
    review_state: Option<ReviewState>,
    #[serde(default)]
    review_id: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    check_name: Option<String>,
    #[serde(default)]
    check_outcome: Option<CheckOutcome>,
    #[serde(default)]
    check_suite_id: Option<String>,
    #[serde(default)]
    via_merge: Option<bool>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    previous_title: Option<String>,
    #[serde(default)]
    edited_at: Option<Timestamp>,
    #[serde(default)]
    thread_reply_only: Option<bool>,
    #[serde(default)]
    removed_observed_at: Option<Timestamp>,
    #[serde(default)]
    message_headline: Option<String>,
    #[serde(default)]
    target_is_login: Option<bool>,
}

impl Serialize for EventMeta {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        MetaJson {
            sha: self.sha(),
            author_date: self.author_date(),
            is_merge_commit: self.is_merge_commit,
            committer: self.committer(),
            time_basis: self.time_basis(),
            review_state: self.review_state,
            review_id: self.review_id(),
            thread_id: self.thread_id(),
            reply_to: self.reply_to(),
            check_name: self.check_name(),
            check_outcome: self.check_outcome,
            check_suite_id: self.check_suite_id(),
            via_merge: self.via_merge,
            target: self.target(),
            previous_title: self.previous_title(),
            edited_at: self.edited_at(),
            thread_reply_only: self.thread_reply_only,
            removed_observed_at: self.removed_observed_at,
            message_headline: self.message_headline(),
            target_is_login: self.target_is_login,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EventMeta {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let json = StoredMetaJson::deserialize(deserializer)?;
        Ok(Self {
            is_merge_commit: json.is_merge_commit,
            review_state: json.review_state,
            check_outcome: json.check_outcome,
            via_merge: json.via_merge,
            thread_reply_only: json.thread_reply_only,
            target_is_login: json.target_is_login,
            removed_observed_at: json.removed_observed_at,
            commit: boxed_unless_empty(CommitDetails {
                sha: json.sha,
                author_date: json.author_date,
                committer: json.committer,
                time_basis: json.time_basis,
                message_headline: json.message_headline,
            }),
            review: boxed_unless_empty(ReviewDetails {
                review_id: json.review_id,
                thread_id: json.thread_id,
                reply_to: json.reply_to,
                edited_at: json.edited_at,
            }),
            check: boxed_unless_empty(CheckDetails {
                check_name: json.check_name,
                check_suite_id: json.check_suite_id,
            }),
            change: boxed_unless_empty(ChangeDetails {
                target: json.target,
                previous_title: json.previous_title,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::EventMeta;

    #[test]
    fn a_group_is_dropped_once_none_of_its_fields_is_set() {
        let mut meta = EventMeta::default();
        meta.set_check_name(Some("build".into()));
        meta.set_check_suite_id(Some("1".into()));
        meta.set_check_name(None);
        assert_eq!(meta.check_suite_id(), Some("1"));
        meta.set_check_suite_id(None);
        assert_eq!(meta, EventMeta::default());
    }

    #[test]
    fn setting_nothing_leaves_metadata_empty() {
        let mut meta = EventMeta::default();
        meta.set_sha(None);
        meta.set_edited_at(None);
        assert_eq!(meta, EventMeta::default());
    }
}
