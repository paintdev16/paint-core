use super::{AuthenticatedClient, AuthenticatedError, playlist_history::require_confirmed_edit};
use crate::{Error, ImportedPlaylist, PlaylistImportReport, PlaylistMatch};
use serde_json::json;

impl AuthenticatedClient {
    /// Resolve all songs before creating a private playlist. If a batch is
    /// rejected or its outcome is unknown, stop and return the destination
    /// and confirmed count in the report. No automatic retries are performed.
    pub async fn import_playlist(
        &self,
        source: &ImportedPlaylist,
        title: &str,
    ) -> Result<PlaylistImportReport, AuthenticatedError> {
        self.session.validate()?;
        if title.trim().is_empty() || title.trim().chars().count() > 150 {
            return Err(Error::InvalidConfig("indica un título válido para la playlist").into());
        }
        let matches = source.resolve(&self.client).await?;
        self.session.validate()?;
        let mut report = PlaylistImportReport {
            playlist: None,
            matches,
            added: 0,
            failure: None,
        };
        let ids: Vec<_> = report
            .matches
            .iter()
            .filter_map(|item| match item {
                PlaylistMatch::Matched(id) => Some(id),
                _ => None,
            })
            .collect();
        if ids.is_empty() {
            return Ok(report);
        }
        let playlist = self.create_playlist(title).await?;
        for batch in ids.chunks(50) {
            let actions:Vec<_>=batch.iter().map(|id|json!({"action":"ACTION_ADD_VIDEO","addedVideoId":id,"dedupeOption":"DEDUPE_OPTION_SKIP"})).collect();
            let result = self
                .post(
                    "/youtubei/v1/browse/edit_playlist",
                    json!({"playlistId":playlist.browse_id,"actions":actions}),
                )
                .await
                .and_then(|response| require_confirmed_edit(&response));
            if let Err(error) = result {
                report.failure = Some(error);
                break;
            }
            report.added += batch.len();
        }
        report.playlist = Some(playlist);
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Client, ClientConfig, ClientContext, auth::SessionManager, parse_m3u};
    use std::time::{Duration, SystemTime};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_partial_json, path},
    };

    #[tokio::test]
    async fn import_playlist_preserves_confirmed_batches_and_skips_duplicates() {
        let server = MockServer::start().await;
        let client = Client::new(ClientConfig {
            base_url: server.uri(),
            context: ClientContext {
                client_version: "1.test".into(),
                language: "es".into(),
                region: "PE".into(),
                visitor_data: None,
            },
            timeout: Duration::from_secs(3),
        })
        .unwrap();
        let mut sessions = SessionManager::default();
        sessions
            .activate("fixture", SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let user = AuthenticatedClient::build(
            &client,
            sessions.lease().unwrap(),
            b"SAPISID=test",
            0,
            None,
        )
        .unwrap();
        let missing = parse_m3u(b"#EXTM3U\nprivate.mp3").unwrap();
        assert!(
            user.import_playlist(&missing, "Test")
                .await
                .unwrap()
                .playlist
                .is_none()
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        let row = json!({"musicResponsiveListItemRenderer":{
            "playlistItemData":{"videoId":"demoTrack00"},
            "flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Song"}]}}}]
        }});
        Mock::given(path("/youtubei/v1/search"))
            .and(body_partial_json(json!({"query":"Song"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "continuationContents":{"musicShelfContinuation":{"contents":[row]}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let by_title =
            parse_m3u(b"#EXTM3U\n#EXTINF:-1,Song\nsecret.mp3\n#EXTINF:-1,Song\nsecond.mp3")
                .unwrap();
        assert_eq!(
            by_title.resolve(&client).await.unwrap(),
            vec![
                PlaylistMatch::Matched("demoTrack00".into()),
                PlaylistMatch::Duplicate("demoTrack00".into())
            ]
        );
        Mock::given(path("/youtubei/v1/playlist/create"))
            .and(body_partial_json(
                json!({"privacyStatus":"PRIVATE","title":"Test"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"playlistId":"PLtest"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/youtubei/v1/browse/edit_playlist"))
            .respond_with(|req: &wiremock::Request| {
                let body = req.body_json::<serde_json::Value>().unwrap();
                assert_eq!(body["playlistId"], "PLtest");
                let actions = body["actions"].as_array().unwrap();
                let status = if actions.len() == 50 {
                    assert_eq!(actions[0]["addedVideoId"], "demoTrack00");
                    "STATUS_SUCCEEDED"
                } else {
                    assert_eq!(actions[0]["addedVideoId"], "demoTrack50");
                    "STATUS_FAILED"
                };
                ResponseTemplate::new(200).set_body_json(json!({"status":status}))
            })
            .expect(2)
            .mount(&server)
            .await;
        let input: String = (0..51)
            .chain([0])
            .map(|i| format!("https://music.youtube.com/watch?v=demoTrack{i:02}\n"))
            .collect();
        let report = user
            .import_playlist(&parse_m3u(input.as_bytes()).unwrap(), "Test")
            .await
            .unwrap();
        assert_eq!(report.added, 50);
        assert_eq!(report.playlist.unwrap().browse_id, "PLtest");
        assert!(matches!(
            report.failure,
            Some(AuthenticatedError::PlaylistMutationRejected)
        ));
        assert_eq!(
            report.matches[51],
            PlaylistMatch::Duplicate("demoTrack00".into())
        );
    }
}
