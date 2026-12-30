use std::collections::HashSet;
use std::fmt;

use serde_json::{Value, json};

use super::LibraryCollectionKind;
use crate::auth::SessionLease;
use crate::parser::joined_text;
use crate::{AuthenticatedClient, AuthenticatedError, LibraryCollectionPage};

/// The labels and available sorting operations supplied by YouTube Music for a collection.
#[derive(Debug)]
#[non_exhaustive]
pub struct LibrarySortMenu {
    pub selected_title: Option<String>,
    pub options: Vec<LibrarySortOption>,
}

/// A server-issued sort reload for one collection in one account activation.
#[derive(Clone)]
#[non_exhaustive]
pub struct LibrarySortOption {
    pub title: String,
    kind: LibraryCollectionKind,
    continuation: String,
    session: SessionLease,
}

impl fmt::Debug for LibrarySortOption {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LibrarySortOption")
            .field("title", &self.title)
            .finish_non_exhaustive()
    }
}

impl AuthenticatedClient {
    /// Loads the first page of the collection in the order selected from its server menu.
    ///
    /// Use an option from `LibraryCollectionPage::sort` with the same account activation.
    pub async fn sort_library_collection(
        &self,
        option: &LibrarySortOption,
    ) -> Result<LibraryCollectionPage, AuthenticatedError> {
        self.require_library_session(&option.session)?;
        let response = self
            .post(
                "/youtubei/v1/browse",
                json!({"browseId": option.kind.browse_id(), "continuation": option.continuation}),
            )
            .await?;
        self.parse_library_collection(&response, option.kind, None, true)
    }
}

pub(super) fn parse_sort_menu(
    response: &Value,
    kind: LibraryCollectionKind,
    session: &SessionLease,
) -> Option<LibrarySortMenu> {
    let button = find_sort_button(response)?;
    let items = button["menu"]["musicMultiSelectMenuRenderer"]["options"].as_array()?;
    let mut seen = HashSet::new();
    let options = items
        .iter()
        .filter_map(|item| {
            let renderer = &item["musicMultiSelectMenuItemRenderer"];
            let title = joined_text(&renderer["title"])?;
            let commands =
                renderer["selectedCommand"]["commandExecutorCommand"]["commands"].as_array()?;
            let continuation = commands.iter().find_map(read_reload_token)?;
            seen.insert(continuation).then(|| LibrarySortOption {
                title,
                kind,
                continuation: continuation.to_owned(),
                session: session.clone(),
            })
        })
        .collect();
    Some(LibrarySortMenu {
        selected_title: joined_text(&button["title"]),
        options,
    })
}

fn find_sort_button(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(fields) => fields
            .get("musicSortFilterButtonRenderer")
            .filter(|button| button["menu"]["musicMultiSelectMenuRenderer"]["options"].is_array())
            .or_else(|| fields.values().find_map(find_sort_button)),
        Value::Array(items) => items.iter().find_map(find_sort_button),
        _ => None,
    }
}

fn read_reload_token(command: &Value) -> Option<&str> {
    let reload = command.get("browseSectionListReloadEndpoint")?;
    if reload.get("formData").is_some() {
        return None;
    }
    reload["continuation"]["reloadContinuationData"]["continuation"]
        .as_str()
        .filter(|token| !token.trim().is_empty())
}
