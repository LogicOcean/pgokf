// SPDX-License-Identifier: AGPL-3.0-only
//! Human authoring & 4-eyes review workflows:
//! document upload, dry-run validation/preview, edit, delete, review queue,
//! and 4-eyes approval/send-back under strict lock ordering.

use pgokf_companion::documents::{Document, now_iso};
use serde::{Deserialize, Serialize};

use crate::db::{BundleFile, ConceptDetail, Db, ReviewItem, SyncOutcome};
use crate::identity::{Principal, Role};
use crate::markdown;
use crate::service::error::ServiceError;
use crate::service::{CatalogService, MAX_UPLOAD_FILES, REVIEW_LIMIT};
use crate::store::DocumentStore;

/// Writable target bundle offered for document uploads.
#[derive(Debug, Clone, Serialize)]
pub struct UploadBundleTarget {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub file_count: i32,
}

/// One uploaded Markdown file.
#[derive(Debug, Clone)]
pub struct UploadFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Input for [`CatalogService::upload_documents`].
#[derive(Debug, Clone)]
pub struct UploadRequest {
    pub bundle_id: Option<i64>,
    pub new_bundle: Option<String>,
    pub directory: String,
    pub files: Vec<UploadFile>,
}

/// Result of a successful document upload.
#[derive(Debug, Clone, Serialize)]
pub struct UploadOutcome {
    pub bundle_id: i64,
    pub count: usize,
    pub added: i32,
    pub updated: i32,
    pub removed: i32,
}

/// Result of a dry-run document check ([`CatalogService::check_document`]).
#[derive(Debug, Clone, Serialize)]
pub struct DocumentCheckResult {
    pub valid: bool,
    pub error: Option<String>,
    pub concept_type: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub body_html: String,
}

/// Result of saving a document edit ([`CatalogService::edit_document`]).
#[derive(Debug, Clone, Serialize)]
pub struct EditOutcome {
    pub bundle_id: i64,
    pub path: String,
    pub changed: bool,
    pub had_verification: bool,
    pub outcome: Option<SyncOutcome>,
}

/// Workflow eligibility flags for one concept.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ConceptWorkflowState {
    pub can_edit: bool,
    pub can_review: bool,
    pub blocker: Option<String>,
}

/// 4-eyes review queue response.
#[derive(Debug, Clone, Serialize)]
pub struct ReviewQueueReport {
    pub items: Vec<ReviewItem>,
    pub truncated: bool,
    pub sources_warning: Option<String>,
}

/// Decision submitted by an approver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewDecision {
    Approve,
    SendBack,
}

impl ReviewDecision {
    /// Parse `"approve"` or `"send-back"`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "approve" => Some(Self::Approve),
            "send-back" => Some(Self::SendBack),
            _ => None,
        }
    }

    /// Canonical string identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::SendBack => "send-back",
        }
    }
}

/// Result of recording a 4-eyes review decision.
#[derive(Debug, Clone, Serialize)]
pub struct ReviewOutcome {
    pub bundle_id: i64,
    pub path: String,
    pub decision: ReviewDecision,
    pub message: String,
    pub outcome: SyncOutcome,
}

enum UploadTarget {
    Existing(DocumentStore),
    New(String),
}

/// Whether `path` names a Markdown file.
#[must_use]
pub fn is_markdown(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// Whether `path` names a skill package manifest (`SKILL.md` at any depth).
#[must_use]
pub fn is_skill_manifest_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower == "skill.md" || lower.ends_with("/skill.md")
}

/// Validate a content bundle name as `register_bundle_content` keys it.
///
/// # Errors
///
/// Returns [`ServiceError::BadRequest`] when the name violates bounds or characters.
pub fn validated_bundle_name(name: &str) -> Result<String, ServiceError> {
    let name = name.trim();
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    if name.is_empty() || name.len() > 64 || !name.chars().all(plain) || name.starts_with('.') {
        return Err(ServiceError::bad_request(
            "A bundle name is 1 to 64 letters, digits, dots, underscores, or hyphens, not \
             starting with a dot.",
        ));
    }
    Ok(name.to_owned())
}

/// Validate a bundle-relative subdirectory path.
///
/// # Errors
///
/// Returns [`ServiceError::BadRequest`] on invalid segments or path traversal.
pub fn validated_directory(dir: &str) -> Result<String, ServiceError> {
    let dir = dir.trim().trim_matches('/');
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let ok = dir.is_empty()
        || dir.split('/').all(|seg| {
            !seg.is_empty() && seg != "." && seg != ".." && seg != ".git" && seg.chars().all(plain)
        });
    if ok && dir.len() <= 200 {
        Ok(dir.to_owned())
    } else {
        Err(ServiceError::bad_request(
            "The directory must be plain path segments (letters, digits, dots, underscores, \
             hyphens) without . or ..",
        ))
    }
}

/// Validate an uploaded Markdown document file name, normalizing spaces to `-`.
///
/// # Errors
///
/// Returns [`ServiceError::BadRequest`] if the file name is not a plain `.md` name.
pub fn validated_file_name(name: &str) -> Result<String, ServiceError> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ');
    let ok = base.len() > 3
        && base.len() <= 200
        && is_markdown(base)
        && !base.starts_with('.')
        && base.chars().all(plain);
    if ok {
        Ok(base.replace(' ', "-"))
    } else {
        Err(ServiceError::bad_request(format!(
            "{name:?} is not a Markdown document name (letters, digits, dots, underscores, \
             hyphens, ending in .md)"
        )))
    }
}

/// Validate a bundle-relative Markdown path (optional subdirectories + `.md` file name),
/// refusing leading/trailing slashes, backslashes, traversal, `.git`, non-Markdown extensions,
/// and skill package manifests (`SKILL.md`).
///
/// # Errors
///
/// Returns [`ServiceError::BadRequest`] if the path is invalid or names a skill manifest.
pub fn validated_document_path(raw: &str) -> Result<String, ServiceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.contains('\\')
    {
        return Err(ServiceError::bad_request(format!(
            "{raw:?} is not a plain bundle-relative Markdown document path."
        )));
    }
    let path = match trimmed.rsplit_once('/') {
        Some((dir, file)) => {
            if dir.split('/').any(str::is_empty) {
                return Err(ServiceError::bad_request(format!(
                    "{raw:?} contains an empty path segment."
                )));
            }
            let valid_dir = validated_directory(dir)?;
            let valid_file = validated_file_name(file)?;
            if valid_dir.is_empty() {
                valid_file
            } else {
                format!("{valid_dir}/{valid_file}")
            }
        }
        None => validated_file_name(trimmed)?,
    };
    if is_skill_manifest_path(&path) {
        return Err(ServiceError::bad_request(format!(
            "{path} is a skill package manifest; skill packages are managed whole rather than \
             uploaded as single documents."
        )));
    }
    Ok(path)
}

/// Validate and stamp provenance (`contribute_new`) on a batch of content-bundle
/// documents using the exact same rules as [`CatalogService::upload_documents`]:
/// - enforces [`MAX_UPLOAD_FILES`]
/// - confines every relative path to plain segments ending in `.md` and rejects `SKILL.md`
/// - requires UTF-8 and valid OKF frontmatter/body
/// - strips any caller-forged `verified` entries and stamps `generated` with `actor`
///
/// # Errors
///
/// Returns [`ServiceError::BadRequest`] if the batch exceeds [`MAX_UPLOAD_FILES`] or any
/// file fails path, UTF-8, provenance, or OKF validation.
pub fn prepare_content_bundle_files(
    actor: &str,
    files: &[BundleFile],
) -> Result<Vec<BundleFile>, ServiceError> {
    if files.len() > MAX_UPLOAD_FILES {
        return Err(ServiceError::bad_request(format!(
            "At most {MAX_UPLOAD_FILES} documents per upload."
        )));
    }
    let now = now_iso();
    let mut prepared = Vec::with_capacity(files.len());
    for file in files {
        let path = validated_document_path(&file.path)?;
        let text = std::str::from_utf8(&file.bytes)
            .map_err(|_| ServiceError::bad_request(format!("{} is not UTF-8 text.", file.path)))?;
        let mut document = Document::parse(text)
            .map_err(|e| ServiceError::bad_request(format!("{}: {e}", file.path)))?;
        document
            .contribute_new(actor, &now)
            .map_err(|why| ServiceError::bad_request(format!("{}: {why}", file.path)))?;
        document
            .validate(&path)
            .map_err(|e| ServiceError::bad_request(format!("{}: {e}", file.path)))?;
        prepared.push(BundleFile {
            path,
            bytes: document.render().into_bytes(),
        });
    }
    Ok(prepared)
}

/// Parse, validate, and render a Markdown OKF document without modifying the catalog.
#[must_use]
pub fn check_document(path: &str, source: &str) -> DocumentCheckResult {
    let normalized = source.replace("\r\n", "\n");
    let checked = Document::parse(&normalized)
        .and_then(|document| document.validate(path).map(|()| document));
    match checked {
        Ok(document) => DocumentCheckResult {
            valid: true,
            error: None,
            concept_type: document.text("type").map(str::to_owned),
            title: Some(document.text("title").unwrap_or("(untitled)").to_owned()),
            description: document.text("description").map(str::to_owned),
            body_html: markdown::render(&document.body),
        },
        Err(problem) => DocumentCheckResult {
            valid: false,
            error: Some(problem),
            concept_type: None,
            title: None,
            description: None,
            body_html: String::new(),
        },
    }
}

impl CatalogService {
    /// Ensure `store_source` is enabled in the catalog before rebuilding content bundles.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] when `store_source` is off.
    pub async fn ensure_sources(&self, db: &Db) -> Result<(), ServiceError> {
        if db.keeps_sources().await? {
            Ok(())
        } else {
            Err(ServiceError::unavailable(
                "The catalog does not keep document sources (its store_source setting is off), so a \
                 document cannot be rebuilt after a change. An admin turns it on with \
                 pgokf.set_config('store_source', 'true') and refreshes the bundles.",
            ))
        }
    }

    /// Refuse modifying or deleting a skill package manifest or member file.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] if `path` belongs to a skill package.
    pub async fn ensure_not_skill_package_path(
        &self,
        writer: &Db,
        bundle_id: i64,
        path: &str,
    ) -> Result<(), ServiceError> {
        if is_skill_manifest_path(path) {
            return Err(ServiceError::bad_request(format!(
                "{path} is a skill package manifest; skill packages are managed whole rather than \
                 changed as single documents."
            )));
        }
        let roots = writer.skill_package_roots(bundle_id).await?;
        for root in roots {
            if root.is_empty() {
                if path.starts_with("scripts/")
                    || path.starts_with("references/")
                    || path.starts_with("assets/")
                {
                    return Err(ServiceError::bad_request(format!(
                        "{path} belongs to the root skill package and cannot be changed individually."
                    )));
                }
            } else if path.starts_with(&format!("{root}/")) {
                return Err(ServiceError::bad_request(format!(
                    "{path} belongs to skill package {root} and cannot be changed individually."
                )));
            }
        }
        Ok(())
    }

    /// Resolve the writable [`DocumentStore`] for `bundle_id`, or an operator-readable reason
    /// why it cannot be edited here.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on database read failures.
    pub async fn open_store(
        &self,
        bundle_id: i64,
    ) -> Result<Result<DocumentStore, String>, ServiceError> {
        let Some((kind, path)) = self.db.bundle_source(bundle_id).await? else {
            return Ok(Err("This bundle is not available.".to_owned()));
        };
        Ok(match kind.as_str() {
            "content" => self
                .db
                .content_bundle(bundle_id)
                .await?
                .map(DocumentStore::Content)
                .ok_or_else(|| "This content bundle is not available.".to_owned()),
            "filesystem" => match self.stores.local_dir(&path) {
                Some(root) if root.is_dir() => Ok(DocumentStore::Directory { bundle_id, root }),
                Some(root) => Err(format!(
                    "This bundle's directory is not reachable here ({} is missing); change the \
                     document at its source.",
                    root.display()
                )),
                None => Err(
                    "This bundle is synced from a directory the UI cannot reach: set \
                     OKF_WEB_BUNDLES_DIR (mounted read-write) to edit it here, or change the \
                     document at its source."
                        .to_owned(),
                ),
            },
            _ => Err(
                "This bundle is synced from an object store; change the document at its source."
                    .to_owned(),
            ),
        })
    }

    /// Verify a store can be safely rebuilt without dropping unstored files or crossing tenants.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] or [`ServiceError::BadRequest`] if unsafe.
    pub async fn ensure_store_sources(
        &self,
        store: &DocumentStore,
        writer: &Db,
    ) -> Result<(), ServiceError> {
        if !store.rebuilds_from_catalog() {
            return Ok(());
        }
        self.ensure_sources(writer).await?;
        if let Some(name) = store.content_name()
            && !writer.content_name_is_only(name, store.bundle_id()).await?
        {
            return Err(ServiceError::bad_request(format!(
                "This site cannot change {name}: a change addresses a content bundle by name, and \
                 in this site's own tenant that name is not this bundle alone. A bundle belonging \
                 to another tenant is changed from a site serving that tenant (OKF_TENANT)."
            )));
        }
        if let Some(carries) = writer.bundle_carries_unstored(store.bundle_id()).await? {
            return Err(ServiceError::bad_request(format!(
                "This bundle carries {carries}. Those are the bundle's own bookkeeping, not \
                 documents, so the catalog keeps no bytes of them - and changing one document \
                 rewrites the whole bundle from what it does keep, which would drop them. The \
                 change is refused rather than made at that cost. A bundle streamed in by an \
                 ingestion companion is changed at its source and re-synced; one built here can \
                 be re-created without those files."
            )));
        }
        Ok(())
    }

    /// Apply document changes/removals under the process mutex and cross-writer advisory lock.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on lock, overwrite refusal, or store apply failures.
    pub async fn apply_change(
        &self,
        writer: &Db,
        store: &DocumentStore,
        changes: Vec<BundleFile>,
        removals: &[String],
    ) -> Result<SyncOutcome, ServiceError> {
        self.apply_change_inner(writer, store, changes, removals, false)
            .await
    }

    /// Same as [`Self::apply_change`], optionally enforcing `forbid_overwrite` strictly inside
    /// the lock for `Role::Uploader`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] if `forbid_overwrite` is true and a target path
    /// already exists, or another [`ServiceError`] on lock/store failure.
    pub async fn apply_change_inner(
        &self,
        writer: &Db,
        store: &DocumentStore,
        changes: Vec<BundleFile>,
        removals: &[String],
        forbid_overwrite: bool,
    ) -> Result<SyncOutcome, ServiceError> {
        let _one_at_a_time = self.rebuilds.lock().await;
        let across_writers = match store.content_name() {
            Some(name) => Some(writer.lock_content_bundle(name).await?),
            None => None,
        };
        let outcome = async {
            if forbid_overwrite {
                for document in &changes {
                    if store.holds(writer, &document.path).await? {
                        return Err(ServiceError::bad_request(format!(
                            "{} already exists in this bundle. Replacing a document needs the editor \
                             role; upload it under a different name, or ask an editor.",
                            document.path
                        )));
                    }
                }
            }
            store
                .apply(writer, changes, removals)
                .await
                .map_err(ServiceError::from)
        }
        .await;
        if let Some(lock) = across_writers {
            lock.release().await;
        }
        outcome
    }

    /// Create a new content bundle with `documents` under the rebuild mutex and advisory lock.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] if a content bundle with `name` already exists.
    pub async fn create_bundle_with(
        &self,
        writer: &Db,
        name: &str,
        documents: Vec<BundleFile>,
    ) -> Result<SyncOutcome, ServiceError> {
        let _one_at_a_time = self.rebuilds.lock().await;
        let across_writers = writer.lock_content_bundle(name).await?;
        let registered = match writer.content_bundle_exists(name).await {
            Ok(false) => writer
                .register_content(name, &documents)
                .await
                .map_err(ServiceError::from),
            Ok(true) => Err(ServiceError::bad_request(format!(
                "A bundle called {name} already exists. Choose it in the list to add to it; \
                 creating it again would replace everything already in it."
            ))),
            Err(error) => Err(ServiceError::from(error)),
        };
        across_writers.release().await;
        registered
    }

    /// Determine whether `principal` can edit or review `concept`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn concept_workflow_state(
        &self,
        principal: Option<&Principal>,
        concept: &ConceptDetail,
    ) -> Result<ConceptWorkflowState, ServiceError> {
        let role = principal.map_or(Role::Viewer, |p| p.role);
        if self.writer.is_none() || (!role.allows(Role::Editor) && !role.allows(Role::Approver)) {
            return Ok(ConceptWorkflowState::default());
        }
        let blocker = match self.open_store(concept.bundle_id).await? {
            Err(reason) => Some(reason),
            Ok(_) if !is_markdown(&concept.path) => Some(
                "Only Markdown documents are edited here; package files come with their skill."
                    .to_owned(),
            ),
            Ok(DocumentStore::Content(_)) if concept.source.is_none() => Some(
                "The catalog holds no source for this document (store_source was off when it was \
                 ingested)."
                    .to_owned(),
            ),
            Ok(_) => None,
        };
        let editable = blocker.is_none();
        Ok(ConceptWorkflowState {
            can_edit: editable && role.allows(Role::Editor),
            can_review: editable && role.allows(Role::Approver),
            blocker: blocker.filter(|_| role.allows(Role::Editor)),
        })
    }

    /// Load a concept's store, metadata, and editable UTF-8 source text.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] when uneditable/non-Markdown/non-UTF-8,
    /// [`ServiceError::NotFound`] when missing or hidden.
    pub async fn editable_document(
        &self,
        bundle_id: i64,
        concept_id: &str,
    ) -> Result<(DocumentStore, ConceptDetail, String), ServiceError> {
        let store = self
            .open_store(bundle_id)
            .await?
            .map_err(ServiceError::bad_request)?;
        let concept = self
            .db
            .concept(bundle_id, concept_id)
            .await?
            .ok_or_else(|| ServiceError::not_found("This concept"))?;
        if !is_markdown(&concept.path) {
            return Err(ServiceError::bad_request(
                "Only Markdown documents are edited here; package files come with their skill.",
            ));
        }
        let source = match store.read(&concept.path).map_err(ServiceError::from)? {
            Some(bytes) => bytes,
            None => concept.source.clone().ok_or_else(|| {
                ServiceError::bad_request(
                    "The catalog holds no source for this document (store_source was off when it \
                     was ingested).",
                )
            })?,
        };
        let text = String::from_utf8(source)
            .map_err(|_| ServiceError::bad_request("The stored source is not UTF-8 text."))?;
        Ok((store, concept, text))
    }

    /// List bundles eligible as upload targets (content bundles + writable local directories).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn upload_bundles(&self) -> Result<Vec<UploadBundleTarget>, ServiceError> {
        let mut targets: Vec<UploadBundleTarget> = self
            .db
            .content_bundles()
            .await?
            .into_iter()
            .map(|b| UploadBundleTarget {
                id: b.id,
                name: b.name,
                kind: "content".to_owned(),
                file_count: b.file_count,
            })
            .collect();
        if self.stores.local_root.is_some() {
            for bundle in self.db.bundles().await? {
                if let Ok(DocumentStore::Directory { .. }) = self.open_store(bundle.id).await? {
                    targets.push(UploadBundleTarget {
                        id: bundle.id,
                        name: bundle.name,
                        kind: "directory".to_owned(),
                        file_count: bundle.file_count,
                    });
                }
            }
        }
        Ok(targets)
    }

    /// Upload one or more Markdown documents into an existing or newly created bundle.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] without a writer, [`ServiceError::BadRequest`] on
    /// invalid names/files/overwrite refusal for `Role::Uploader`, or another [`ServiceError`].
    pub async fn upload_documents(
        &self,
        who: &Principal,
        req: UploadRequest,
    ) -> Result<UploadOutcome, ServiceError> {
        let writer = self.writer()?;
        if req.files.is_empty() {
            return Err(ServiceError::bad_request(
                "Choose at least one Markdown document.",
            ));
        }
        if req.files.len() > MAX_UPLOAD_FILES {
            return Err(ServiceError::bad_request(format!(
                "At most {MAX_UPLOAD_FILES} documents per upload."
            )));
        }
        let target = if let Some(id) = req.bundle_id {
            let store = self
                .open_store(id)
                .await?
                .map_err(ServiceError::bad_request)?;
            self.ensure_store_sources(&store, writer).await?;
            UploadTarget::Existing(store)
        } else {
            self.ensure_sources(writer).await?;
            let name = validated_bundle_name(req.new_bundle.as_deref().unwrap_or(""))?;
            if writer.content_bundle_exists(&name).await? {
                return Err(ServiceError::bad_request(format!(
                    "A bundle called {name} already exists. Choose it in the list to add to it; \
                     creating it again would replace everything already in it."
                )));
            }
            UploadTarget::New(name)
        };
        let directory = validated_directory(&req.directory)?;
        let now = now_iso();
        let actor = who.actor();
        let mut documents = Vec::with_capacity(req.files.len());
        for file in &req.files {
            let file_name = validated_file_name(&file.name)?;
            let path = if directory.is_empty() {
                file_name
            } else {
                format!("{directory}/{file_name}")
            };
            if is_skill_manifest_path(&path) {
                return Err(ServiceError::bad_request(format!(
                    "{path} is a skill package manifest; skill packages are managed whole rather than \
                     uploaded as single documents."
                )));
            }
            if let UploadTarget::Existing(store) = &target {
                self.ensure_not_skill_package_path(writer, store.bundle_id(), &path)
                    .await?;
            }
            let text = std::str::from_utf8(&file.bytes).map_err(|_| {
                ServiceError::bad_request(format!("{} is not UTF-8 text.", file.name))
            })?;
            let mut document = Document::parse(text)
                .map_err(|e| ServiceError::bad_request(format!("{}: {e}", file.name)))?;
            document
                .contribute_new(&actor, &now)
                .map_err(|why| ServiceError::bad_request(format!("{}: {why}", file.name)))?;
            document
                .validate(&path)
                .map_err(|e| ServiceError::bad_request(format!("{}: {e}", file.name)))?;
            documents.push(BundleFile {
                path,
                bytes: document.render().into_bytes(),
            });
        }
        let forbid_overwrite = !who.role.allows(Role::Editor);
        let count = documents.len();
        let outcome = match &target {
            UploadTarget::Existing(store) => {
                self.apply_change_inner(writer, store, documents, &[], forbid_overwrite)
                    .await?
            }
            UploadTarget::New(name) => self.create_bundle_with(writer, name, documents).await?,
        };
        eprintln!(
            "pgokf-service: {actor} uploaded {count} document(s) into bundle {} ({} added, {} updated)",
            outcome.bundle_id, outcome.added, outcome.updated
        );
        Ok(UploadOutcome {
            bundle_id: outcome.bundle_id,
            count,
            added: outcome.added,
            updated: outcome.updated,
            removed: outcome.removed,
        })
    }

    /// Save an edited Markdown document, superseding prior verifications so it returns to review.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] on invalid OKF document or uneditable store,
    /// [`ServiceError::NotFound`] if missing, or [`ServiceError::Unavailable`] without a writer.
    pub async fn edit_document(
        &self,
        who: &Principal,
        bundle_id: i64,
        concept_id: &str,
        content: &str,
    ) -> Result<EditOutcome, ServiceError> {
        let writer = self.writer()?;
        let (store, concept, current) = self.editable_document(bundle_id, concept_id).await?;
        self.ensure_store_sources(&store, writer).await?;
        self.ensure_not_skill_package_path(writer, bundle_id, &concept.path)
            .await?;
        let submitted = content.replace("\r\n", "\n");
        if submitted == current {
            return Ok(EditOutcome {
                bundle_id,
                path: concept.path,
                changed: false,
                had_verification: false,
                outcome: None,
            });
        }
        let stored = Document::parse(&current).ok();
        let actor = who.actor();
        let document = Document::parse(&submitted)
            .and_then(|mut doc| {
                doc.contribute_edit(&actor, &now_iso(), stored.as_ref());
                doc.validate(&concept.path).map(|()| doc)
            })
            .map_err(ServiceError::bad_request)?;
        let had_verification = stored
            .as_ref()
            .is_some_and(Document::has_human_verification);
        let outcome = self
            .apply_change(
                writer,
                &store,
                vec![BundleFile {
                    path: concept.path.clone(),
                    bytes: document.render().into_bytes(),
                }],
                &[],
            )
            .await?;
        eprintln!("pgokf-service: {actor} edited {bundle_id}:{}", concept.path);
        Ok(EditOutcome {
            bundle_id,
            path: concept.path,
            changed: true,
            had_verification,
            outcome: Some(outcome),
        })
    }

    /// Delete one Markdown document from its bundle.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] without a writer, [`ServiceError::NotFound`] if
    /// missing, or [`ServiceError::BadRequest`] if uneditable or part of a skill package.
    pub async fn delete_document(
        &self,
        who: &Principal,
        bundle_id: i64,
        concept_id: &str,
    ) -> Result<(String, SyncOutcome), ServiceError> {
        let writer = self.writer()?;
        let (store, concept, _) = self.editable_document(bundle_id, concept_id).await?;
        self.ensure_store_sources(&store, writer).await?;
        self.ensure_not_skill_package_path(writer, bundle_id, &concept.path)
            .await?;
        let outcome = self
            .apply_change(
                writer,
                &store,
                Vec::new(),
                std::slice::from_ref(&concept.path),
            )
            .await?;
        eprintln!(
            "pgokf-service: {} deleted {bundle_id}:{}",
            who.actor(),
            concept.path
        );
        Ok((concept.path, outcome))
    }

    /// Load the 4-eyes human review queue.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] without a writer or catalog read errors.
    pub async fn review_queue(&self) -> Result<ReviewQueueReport, ServiceError> {
        let writer = self.writer()?;
        let sources_warning = self
            .ensure_sources(writer)
            .await
            .err()
            .map(|e| e.message().to_owned());
        let mut items = self.db.review_queue(REVIEW_LIMIT + 1).await?;
        let truncated = i64::try_from(items.len()).unwrap_or(i64::MAX) > REVIEW_LIMIT;
        items.truncate(usize::try_from(REVIEW_LIMIT).unwrap_or(usize::MAX));
        Ok(ReviewQueueReport {
            items,
            truncated,
            sources_warning,
        })
    }

    /// Record a 4-eyes review decision (`approve` or `send-back`) strictly under
    /// `rebuilds` mutex + `PostgreSQL` advisory lock, verifying optimistic `expected_hash`
    /// (`Conflict`) and author separation (`Forbidden`).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Conflict`] on `expected_hash` mismatch,
    /// [`ServiceError::Forbidden`] on self-approval, [`ServiceError::BadRequest`] on
    /// malformed/uneditable document, or [`ServiceError::Unavailable`] without a writer.
    pub async fn review_concept(
        &self,
        who: &Principal,
        bundle_id: i64,
        concept_id: &str,
        decision: ReviewDecision,
        note: Option<&str>,
        expected_hash: Option<&str>,
    ) -> Result<ReviewOutcome, ServiceError> {
        let writer = self.writer()?;
        let initial_store = self
            .open_store(bundle_id)
            .await?
            .map_err(ServiceError::bad_request)?;
        self.ensure_store_sources(&initial_store, writer).await?;
        let actor = who.actor();

        let _one_at_a_time = self.rebuilds.lock().await;
        let across_writers = match initial_store.content_name() {
            Some(name) => Some(writer.lock_content_bundle(name).await?),
            None => None,
        };
        let result = async {
            let (store, concept, current) = self.editable_document(bundle_id, concept_id).await?;
            self.ensure_not_skill_package_path(writer, bundle_id, &concept.path)
                .await?;
            if let Some(expected) = expected_hash
                && expected != concept.file_hash
            {
                return Err(ServiceError::conflict(
                    "This document changed while you were reviewing it; reload the page and review \
                     the latest version.",
                ));
            }
            let mut document = Document::parse(&current).map_err(|e| {
                ServiceError::bad_request(format!("The stored document does not parse: {e}"))
            })?;
            let message = apply_review_decision(&mut document, &actor, decision, note)?;
            document.validate(&concept.path).map_err(|e| {
                ServiceError::bad_request(format!("The reviewed document would not parse: {e}"))
            })?;
            let outcome = store
                .apply(
                    writer,
                    vec![BundleFile {
                        path: concept.path.clone(),
                        bytes: document.render().into_bytes(),
                    }],
                    &[],
                )
                .await
                .map_err(ServiceError::from)?;
            Ok((concept.path, message, outcome))
        }
        .await;
        if let Some(lock) = across_writers {
            lock.release().await;
        }
        let (path, message, outcome) = result?;
        eprintln!(
            "pgokf-service: {actor} reviewed {bundle_id}:{path} ({})",
            decision.as_str()
        );
        Ok(ReviewOutcome {
            bundle_id,
            path,
            decision,
            message: message.to_owned(),
            outcome,
        })
    }
}

/// Pure 4-eyes review mutation helper, extracted so self-approval and send-back
/// rules can also be unit-tested directly without a live database.
///
/// # Errors
///
/// Returns [`ServiceError::Forbidden`] when `decision` is [`ReviewDecision::Approve`]
/// and `actor` matches the document's `generated` actor.
pub fn apply_review_decision(
    document: &mut Document,
    actor: &str,
    decision: ReviewDecision,
    note: Option<&str>,
) -> Result<&'static str, ServiceError> {
    match decision {
        ReviewDecision::Approve => {
            if document.actor_of("generated").as_deref() == Some(actor) {
                return Err(ServiceError::forbidden(
                    "You cannot approve a document you authored or last edited; ask another \
                     approver to review it.",
                ));
            }
            document.record_verification(actor, &now_iso(), note);
            Ok("Approved: the document is now human-reviewed.")
        }
        ReviewDecision::SendBack => {
            document.send_back(actor, &now_iso(), note);
            Ok("Sent back: the document is a draft again.")
        }
    }
}
