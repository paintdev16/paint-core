use std::fmt;

use super::{AuthenticatedClient, AuthenticatedError};
use crate::auth::{SessionError, SessionLease};
use crate::client::{RadioInput, radio_query};
use crate::parser::parse_radio_response;
use crate::{Error, RadioChip, RadioContinuation, RadioSource, RadioTuning, Track};

/// One page of an authenticated radio.
#[derive(Debug)]
#[non_exhaustive]
pub struct PersonalRadioPage {
    pub tracks: Vec<Track>,
    pub chips: Vec<RadioChip>,
    pub continuation: Option<PersonalRadioContinuation>,
}

/// An authenticated radio cursor valid only in the activation that issued it.
pub struct PersonalRadioContinuation {
    cursor: RadioContinuation,
    session: SessionLease,
}

impl PersonalRadioContinuation {
    pub(crate) fn dedup_key(&self) -> String {
        self.cursor.dedup_key()
    }
}

impl fmt::Debug for PersonalRadioContinuation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PersonalRadioContinuation([REDACTED])")
    }
}

impl AuthenticatedClient {
    /// Starts a song-seeded radio using the signed-in account and the requested tuning.
    pub fn personal_radio(
        &self,
        video_id: &str,
        tuning: RadioTuning,
    ) -> impl std::future::Future<Output = Result<PersonalRadioPage, AuthenticatedError>> + Send + '_
    {
        let source = RadioSource::song(video_id, tuning);
        async move { self.personal_radio_page(source?, None).await }
    }

    /// Starts a mix playlist radio (such as an `RDAT…` chip mix) using the signed-in account.
    pub fn personal_radio_from_playlist(
        &self,
        playlist_id: &str,
    ) -> impl std::future::Future<Output = Result<PersonalRadioPage, AuthenticatedError>> + Send + '_
    {
        let source = crate::public_playlist_id(playlist_id.trim())
            .filter(|id| id.len() > 4 && id.starts_with('R'))
            .map(|id| RadioSource {
                video_id: None,
                playlist_id: id.to_owned(),
                params: Some("wAEB"),
            })
            .ok_or_else(|| AuthenticatedError::from(Error::InvalidPlaylistId));
        async move { self.personal_radio_page(source?, None).await }
    }

    /// Continues an authenticated radio from the same account activation.
    pub fn next_personal_radio(
        &self,
        continuation: &PersonalRadioContinuation,
    ) -> impl std::future::Future<Output = Result<PersonalRadioPage, AuthenticatedError>> + Send + '_
    {
        let valid = self
            .session
            .validate()
            .map_err(AuthenticatedError::from)
            .and_then(|()| {
                if self.session.matches(&continuation.session) {
                    Ok(continuation.cursor.clone())
                } else {
                    Err(SessionError::DifferentSession.into())
                }
            });
        async move {
            let cursor = valid?;
            let source = cursor.source.clone();
            self.personal_radio_page(source, Some(cursor)).await
        }
    }

    async fn personal_radio_page(
        &self,
        source: RadioSource,
        cursor: Option<RadioContinuation>,
    ) -> Result<PersonalRadioPage, AuthenticatedError> {
        let input = serde_json::to_value(RadioInput::new(&source, cursor.as_ref()))
            .map_err(|_| Error::Decode)?;
        let request = {
            let query = radio_query(cursor.as_ref());
            self.client.music_request(
                "/youtubei/v1/next",
                input,
                query.as_ref().map_or(&[], |pairs| pairs.as_slice()),
            )
        };
        let (body, _) = self
            .send_authenticated_request(request, super::UnauthorizedPolicy::ExpireSession)
            .await?;
        let response = self.authenticated_json(&body, super::UnauthorizedPolicy::ExpireSession)?;
        let page = parse_radio_response(&response, &source)?;
        Ok(PersonalRadioPage {
            tracks: page.tracks,
            chips: page.chips,
            continuation: page.continuation.map(|cursor| PersonalRadioContinuation {
                cursor,
                session: self.session.clone(),
            }),
        })
    }
}
