use std::fmt;

use serde::Serialize;
use serde_json::json;

use super::{BrowseContinuationInput, BrowseInput, Client, Operation};
use crate::parser::discovery_catalog::{parse_artist_catalog, parse_artist_section_page};
use crate::{Artist, CatalogRow, Error, PublicFeedPage, is_catalog_browse_id};

#[cfg(test)]
mod tests;

/// The artist overview and the distinct shelves returned by YouTube Music.
#[derive(Debug)]
#[non_exhaustive]
pub struct ArtistCatalogPage {
    pub artist: Artist,
    pub sections: Vec<ArtistCatalogSection>,
    /// Channel ID used when following the artist, when supplied by the service.
    pub subscription_channel_id: Option<String>,
    /// Optional radio seed supplied by the artist's radio button.
    pub radio_playlist_id: Option<String>,
}

/// One shelf, including the locally translated name supplied by the service.
#[derive(Debug)]
#[non_exhaustive]
pub struct ArtistCatalogSection {
    pub title: Option<String>,
    pub rows: Vec<CatalogRow>,
    pub browse_link: Option<ArtistCatalogLink>,
}

/// Opaque navigation target for opening the full contents of an artist shelf.
#[derive(Clone)]
pub struct ArtistCatalogLink {
    pub(crate) browse_id: String,
    pub(crate) params: Option<String>,
}

impl fmt::Debug for ArtistCatalogLink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ArtistCatalogLink([REDACTED])")
    }
}

/// One page of the expanded artist shelf.
#[derive(Debug)]
#[non_exhaustive]
pub struct ArtistSectionPage {
    pub rows: Vec<CatalogRow>,
    pub continuation: Option<ArtistSectionContinuation>,
}

/// Opaque continuation issued while reading a particular artist shelf.
pub struct ArtistSectionContinuation {
    pub(crate) link: ArtistCatalogLink,
    pub(crate) token: String,
    pub(crate) transport: ArtistCursorTransport,
}

pub(crate) enum ArtistCursorTransport {
    Query,
    Json,
}

impl fmt::Debug for ArtistSectionContinuation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ArtistSectionContinuation([REDACTED])")
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtistSectionInput<'a> {
    browse_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'a str>,
}

impl Client {
    /// Loads the public chart sections for a two-letter country code or `ZZ` for global.
    ///
    /// The country is a chart selection and does not modify the client's region.
    pub async fn charts_for_country(&self, country: &str) -> Result<PublicFeedPage, Error> {
        let country = country.trim();
        if country.len() != 2 || !country.bytes().all(|byte| byte.is_ascii_alphabetic()) {
            return Err(Error::InvalidConfig(
                "indica un código de país de dos letras",
            ));
        }
        self.fetch_public_feed(json!({
            "browseId":"FEmusic_charts",
            "formData":{"selectedValues":[country.to_ascii_uppercase()]}
        }))
        .await
    }

    /// Opens the artist's public page with the original rows for every recognized shelf.
    pub async fn artist_catalog(&self, browse_id: &str) -> Result<ArtistCatalogPage, Error> {
        let browse_id = browse_id.trim();
        if !is_catalog_browse_id(browse_id) {
            return Err(Error::InvalidArtistId);
        }
        let bytes = self
            .send(Operation::Artist, BrowseInput { browse_id })
            .await?;
        self.inspect_parse(Operation::Artist, parse_artist_catalog(&bytes, browse_id))
    }

    /// Opens the full shelf represented by a link returned in the artist overview.
    pub async fn artist_catalog_section(
        &self,
        link: &ArtistCatalogLink,
    ) -> Result<ArtistSectionPage, Error> {
        self.fetch_artist_section(link, &[]).await
    }

    /// Loads the next page of the artist shelf that issued this continuation.
    pub async fn next_artist_catalog_section(
        &self,
        cursor: &ArtistSectionContinuation,
    ) -> Result<ArtistSectionPage, Error> {
        match cursor.transport {
            ArtistCursorTransport::Query => {
                self.fetch_artist_section(
                    &cursor.link,
                    &[("ctoken", &cursor.token), ("continuation", &cursor.token)],
                )
                .await
            }
            ArtistCursorTransport::Json => {
                let bytes = self
                    .send(
                        Operation::Artist,
                        BrowseContinuationInput {
                            continuation: &cursor.token,
                        },
                    )
                    .await?;
                self.inspect_parse(
                    Operation::Artist,
                    parse_artist_section_page(&bytes, &cursor.link),
                )
            }
        }
    }

    async fn fetch_artist_section(
        &self,
        link: &ArtistCatalogLink,
        continuation: &[(&str, &str)],
    ) -> Result<ArtistSectionPage, Error> {
        let bytes = self
            .send_with_query(
                Operation::Artist,
                ArtistSectionInput {
                    browse_id: &link.browse_id,
                    params: link.params.as_deref(),
                },
                continuation,
            )
            .await?;
        self.inspect_parse(Operation::Artist, parse_artist_section_page(&bytes, link))
    }
}
