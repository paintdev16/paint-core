/// Artist diversity in a song-seeded radio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioVariety {
    Low,
    High,
}

/// How far the radio should explore unfamiliar music.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioDiscovery {
    Familiar,
    Discover,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioSelection {
    Popular,
    HiddenGems,
    NewReleases,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioMood {
    PumpUp,
    Chill,
    Upbeat,
    Downbeat,
    Focus,
}

/// Optional settings for a YouTube Music radio seeded by a song.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RadioTuning {
    pub variety: Option<RadioVariety>,
    pub discovery: Option<RadioDiscovery>,
    pub selection: Option<RadioSelection>,
    pub mood: Option<RadioMood>,
}

impl RadioTuning {
    pub(crate) fn playlist_id(self, seed: &str) -> Option<String> {
        let parts = [
            self.mood.map(|value| match value {
                RadioMood::PumpUp => "mY",
                RadioMood::Chill => "mX",
                RadioMood::Upbeat => "mb",
                RadioMood::Downbeat => "mc",
                RadioMood::Focus => "ma",
            }),
            self.selection.map(|value| match value {
                RadioSelection::Popular => "pY",
                RadioSelection::HiddenGems => "pX",
                RadioSelection::NewReleases => "dX",
            }),
            self.discovery.map(|value| match value {
                RadioDiscovery::Familiar => "iY",
                RadioDiscovery::Discover => "iX",
            }),
            self.variety.map(|value| match value {
                RadioVariety::Low => "rX",
                RadioVariety::High => "rZ",
            }),
        ];
        if parts.iter().all(Option::is_none) {
            return None;
        }
        let mut id = String::from("RDAT");
        for part in parts.into_iter().flatten() {
            id.push_str(part);
        }
        id.push('v');
        id.push_str(seed);
        Some(id)
    }
}

impl crate::RadioSource {
    pub(crate) fn song(video_id: &str, tuning: RadioTuning) -> Result<Self, crate::Error> {
        let video_id = video_id.trim();
        if !crate::is_youtube_video_id(video_id) {
            return Err(crate::Error::InvalidVideoId);
        }
        Ok(match tuning.playlist_id(video_id) {
            Some(playlist_id) => Self {
                video_id: None,
                playlist_id,
                params: None,
            },
            None => Self {
                video_id: Some(video_id.to_owned()),
                playlist_id: format!("RDAMVM{video_id}"),
                params: Some("wAEB8gECeAE%3D"),
            },
        })
    }
}
