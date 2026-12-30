use std::{collections::HashSet, fmt};

use serde_json::{Value, json};

use super::{AuthenticatedClient, AuthenticatedError};
use crate::auth::{SessionError, SessionLease};
use crate::parser::{joined_text, parse_thumbnails};
use crate::{Error, TrackThumbnail};

/// Artist offered by YouTube Music to tune the account's recommendations.
#[non_exhaustive]
pub struct TasteArtist {
    pub name: String,
    pub thumbnails: Vec<TrackThumbnail>,
    selection: String,
    impression: String,
}

impl fmt::Debug for TasteArtist {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TasteArtist")
            .field("name", &self.name)
            .field("thumbnails", &self.thumbnails)
            .finish_non_exhaustive()
    }
}

/// Suggested choices for one activation. These are not the user's current selections.
pub struct TasteProfile {
    artists: Vec<TasteArtist>,
    session: SessionLease,
}

impl fmt::Debug for TasteProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TasteProfile")
            .field("artists", &self.artists)
            .finish_non_exhaustive()
    }
}

impl TasteProfile {
    pub fn artists(&self) -> &[TasteArtist] {
        &self.artists
    }
}

impl AuthenticatedClient {
    /// Reads the artist choices offered to the active account.
    pub async fn taste_profile(&self) -> Result<TasteProfile, AuthenticatedError> {
        let response = self.browse("FEmusic_tastebuilder", None).await?;
        let groups = response
            .pointer("/contents/tastebuilderRenderer/contents")
            .and_then(Value::as_array)
            .ok_or(Error::Compatibility)?;
        let artists = groups
            .iter()
            .filter_map(|group| {
                group
                    .pointer("/tastebuilderItemListRenderer/contents")?
                    .as_array()
            })
            .flatten()
            .filter_map(parse_artist)
            .collect();
        Ok(TasteProfile {
            artists,
            session: self.session.clone(),
        })
    }

    /// Applies selected artist indices from a profile issued to this activation.
    pub async fn update_taste_profile(
        &self,
        profile: &TasteProfile,
        selected_indices: &[usize],
    ) -> Result<(), AuthenticatedError> {
        self.session.validate()?;
        if !self.session.matches(&profile.session) {
            return Err(SessionError::DifferentSession.into());
        }
        if profile.artists.is_empty() {
            return Err(Error::InvalidConfig("el perfil de gustos no contiene artistas").into());
        }
        let mut seen = HashSet::new();
        let mut selections = Vec::new();
        for index in selected_indices {
            let artist = profile.artists.get(*index).ok_or(Error::InvalidConfig(
                "indica una opción válida del perfil de gustos",
            ))?;
            if seen.insert(artist.selection.as_str()) {
                selections.push(&artist.selection);
            }
        }
        let impressions: Vec<_> = profile
            .artists
            .iter()
            .map(|artist| &artist.impression)
            .collect();
        self.post(
            "/youtubei/v1/browse",
            json!({
                "browseId": "FEmusic_home",
                "formData": {"selectedValues": selections, "impressionValues": impressions}
            }),
        )
        .await?;
        Ok(())
    }
}

fn parse_artist(value: &Value) -> Option<TasteArtist> {
    let item = value.get("tastebuilderItemRenderer")?;
    let token = |field: &str| {
        item[field]
            .as_str()
            .filter(|token| !token.trim().is_empty())
            .map(str::to_owned)
    };
    Some(TasteArtist {
        name: joined_text(&item["title"])?,
        thumbnails: parse_thumbnails(&item["thumbnail"]),
        selection: token("selectionFormValue")?,
        impression: token("impressionFormValue")?,
    })
}
