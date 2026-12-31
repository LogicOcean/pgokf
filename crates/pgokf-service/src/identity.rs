// SPDX-License-Identifier: AGPL-3.0-only
//! Core catalog identity primitives: [`Role`], [`Principal`], and
//! [`valid_subject`].
//!
//! Kept UI- and HTTP-free so both headless service consumers (`pgokf-service`)
//! and browser/API front-ends (`pgokf-web`) enforce identical role ordering
//! and actor naming (`human:<subject>`).

use std::fmt;

use serde::{Deserialize, Serialize};

/// What a person may do, as a ladder: each role holds every role below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Read everything the reader role can see (the default for everyone).
    Viewer,
    /// Upload documents into a content bundle.
    Uploader,
    /// Edit or delete documents in a content bundle.
    Editor,
    /// Approve documents (record a human verification) or send them back.
    Approver,
    /// Everything, reserved for operators.
    Admin,
}

impl Role {
    /// Every role, lowest first.
    #[must_use]
    pub const fn all() -> &'static [Role] {
        &[
            Role::Viewer,
            Role::Uploader,
            Role::Editor,
            Role::Approver,
            Role::Admin,
        ]
    }

    /// The identifier used in files, flags, and headers.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Uploader => "uploader",
            Role::Editor => "editor",
            Role::Approver => "approver",
            Role::Admin => "admin",
        }
    }

    /// Parse a role identifier (`viewer`, `uploader`, `editor`, `approver`, `admin`).
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        let id = id.trim();
        Self::all().iter().copied().find(|r| r.id() == id)
    }

    /// Whether this role holds `required` (the ladder).
    #[must_use]
    pub fn allows(self, required: Role) -> bool {
        self >= required
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// An authenticated person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    /// The stable identifier (a login name or an email), safe for an OKF
    /// actor string.
    pub subject: String,
    /// What the page shows.
    pub display: String,
    pub role: Role,
}

impl Principal {
    /// The OKF actor written into documents this person touches.
    #[must_use]
    pub fn actor(&self) -> String {
        format!("human:{}", self.subject)
    }
}

/// The longest subject accepted from a header, a provider, or a sign-in.
const SUBJECT_MAX: usize = 128;

/// A subject is one token of plain characters: letters, digits, and the
/// punctuation found in logins and email addresses. Anything else (spaces,
/// control characters, YAML syntax) is refused so the actor string it
/// becomes stays a single, unambiguous identifier.
#[must_use]
pub fn valid_subject(subject: &str) -> bool {
    !subject.is_empty()
        && subject.len() <= SUBJECT_MAX
        && subject
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | '+'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_form_a_ladder_and_round_trip_their_ids() {
        // Arrange / Act / Assert
        assert!(Role::Admin.allows(Role::Viewer));
        assert!(Role::Editor.allows(Role::Uploader));
        assert!(!Role::Uploader.allows(Role::Editor));
        assert!(Role::Viewer.allows(Role::Viewer));
        for role in Role::all() {
            assert_eq!(Role::parse(role.id()), Some(*role));
        }
        assert_eq!(Role::parse("owner"), None);
    }

    #[test]
    fn subjects_are_single_plain_tokens() {
        // Arrange / Act / Assert
        assert!(valid_subject("alice"));
        assert!(valid_subject("alice.b@example.com"));
        assert!(!valid_subject(""));
        assert!(!valid_subject("alice smith"));
        assert!(!valid_subject("a:b"));
        assert!(!valid_subject(&"x".repeat(129)));
    }

    #[test]
    fn principal_actor_uses_human_prefix() {
        // Arrange
        let principal = Principal {
            subject: "alice".to_owned(),
            display: "Alice".to_owned(),
            role: Role::Approver,
        };

        // Act / Assert
        assert_eq!(principal.actor(), "human:alice");
    }
}
