use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use crate::Error;

/// A podcast feed read from RSS 2.0.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PodcastRssFeed {
    pub title: String,
    pub description: Option<String>,
    pub author: Option<String>,
    pub image_url: Option<String>,
    pub episodes: Vec<PodcastRssEpisode>,
}

/// An audio episode from an RSS podcast feed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PodcastRssEpisode {
    pub guid: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub published: Option<String>,
    pub duration_seconds: Option<u32>,
    pub audio_url: String,
    pub image_url: Option<String>,
}

#[derive(Default)]
struct EpisodeBuilder {
    guid: Option<String>,
    title: Option<String>,
    description: Option<String>,
    published: Option<String>,
    duration_seconds: Option<u32>,
    duration_text: Option<String>,
    audio_url: Option<String>,
    image_url: Option<String>,
}

pub(crate) fn parse(body: &[u8]) -> Result<PodcastRssFeed, Error> {
    let xml = std::str::from_utf8(body).map_err(|_| Error::Decode)?;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut feed = PodcastRssFeed {
        title: String::new(),
        description: None,
        author: None,
        image_url: None,
        episodes: Vec::new(),
    };
    let mut episode: Option<EpisodeBuilder> = None;
    let mut tag_stack: Vec<String> = Vec::new();
    let mut root_seen = false;
    loop {
        match reader.read_event() {
            Err(_) => return Err(Error::Decode),
            Ok(Event::Eof) => break,
            Ok(Event::Start(element)) => {
                let name = local_name(element.name().as_ref()).to_owned();
                if !root_seen {
                    root_seen = name == "rss" || name == "RDF";
                }
                if name == "item" {
                    episode = Some(EpisodeBuilder::default());
                }
                if name == "enclosure"
                    && let Some(current) = episode.as_mut()
                    && let Some(url) = attribute(&element, "url")?
                {
                    let media_type = attribute(&element, "type")?;
                    if media_type
                        .as_deref()
                        .is_none_or(|kind| kind.starts_with("audio/"))
                    {
                        current.audio_url = safe_http_url(&url);
                    }
                }
                if name == "image"
                    && let Some(url) = attribute(&element, "href")?.or(attribute(&element, "url")?)
                {
                    if let Some(current) = episode.as_mut() {
                        current.image_url = safe_http_url(&url);
                    } else if feed.image_url.is_none() {
                        feed.image_url = safe_http_url(&url);
                    }
                }
                tag_stack.push(name);
            }
            Ok(Event::Empty(element)) => {
                let name = local_name(element.name().as_ref()).to_owned();
                if name == "enclosure"
                    && let Some(current) = episode.as_mut()
                    && let Some(url) = attribute(&element, "url")?
                {
                    let media_type = attribute(&element, "type")?;
                    if media_type
                        .as_deref()
                        .is_none_or(|kind| kind.starts_with("audio/"))
                    {
                        current.audio_url = safe_http_url(&url);
                    }
                }
                if name == "image"
                    && let Some(url) = attribute(&element, "href")?.or(attribute(&element, "url")?)
                {
                    if let Some(current) = episode.as_mut() {
                        current.image_url = safe_http_url(&url);
                    } else if feed.image_url.is_none() {
                        feed.image_url = safe_http_url(&url);
                    }
                }
            }
            Ok(Event::Text(text)) => {
                let value = text.xml_content(XmlVersion::Implicit1_0).into_owned();
                if tag_stack.last().is_some_and(|tag| tag == "url")
                    && tag_stack
                        .iter()
                        .rev()
                        .nth(1)
                        .is_some_and(|tag| tag == "image")
                    && let Some(url) = safe_http_url(value.trim())
                {
                    if let Some(current) = episode.as_mut() {
                        current.image_url.get_or_insert(url);
                    } else {
                        feed.image_url.get_or_insert(url);
                    }
                }
                append_field(&mut feed, episode.as_mut(), &tag_stack, &value);
            }
            Ok(Event::CData(text)) => {
                append_field(
                    &mut feed,
                    episode.as_mut(),
                    &tag_stack,
                    &text.xml_content(XmlVersion::Implicit1_0),
                );
            }
            Ok(Event::GeneralRef(reference)) => {
                let value = reference
                    .resolve_char_ref()
                    .ok()
                    .flatten()
                    .map(|ch| ch.to_string())
                    .or_else(|| {
                        quick_xml::escape::resolve_predefined_entity(&reference).map(str::to_owned)
                    });
                if let Some(value) = value {
                    append_field(&mut feed, episode.as_mut(), &tag_stack, &value);
                }
            }
            Ok(Event::End(element)) => {
                let name = local_name(element.name().as_ref()).to_owned();
                if name == "item"
                    && let Some(current) = episode.take()
                    && let (Some(title), Some(audio_url)) = (current.title, current.audio_url)
                {
                    feed.episodes.push(PodcastRssEpisode {
                        guid: clean(current.guid),
                        title: title.trim().to_owned(),
                        description: clean(current.description),
                        published: clean(current.published),
                        duration_seconds: current
                            .duration_text
                            .as_deref()
                            .and_then(|value| parse_duration(value.trim()))
                            .or(current.duration_seconds),
                        audio_url,
                        image_url: current.image_url,
                    });
                }
                tag_stack.pop();
            }
            Ok(_) => {}
        }
    }
    if !root_seen || feed.title.trim().is_empty() {
        return Err(Error::Compatibility);
    }
    feed.title = feed.title.trim().to_owned();
    feed.description = clean(feed.description);
    feed.author = clean(feed.author);
    Ok(feed)
}

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or_default()
}

fn attribute(element: &BytesStart<'_>, key: &str) -> Result<Option<String>, Error> {
    element
        .attributes()
        .with_checks(true)
        .find_map(|attribute| match attribute {
            Ok(attribute) if attribute.key.local_name().as_ref() == key => Some(
                attribute
                    .normalized_value(XmlVersion::Implicit1_0)
                    .map(|value| value.into_owned())
                    .map_err(|_| Error::Decode),
            ),
            Ok(_) => None,
            Err(_) => Some(Err(Error::Decode)),
        })
        .transpose()
}

fn safe_http_url(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    matches!(url.scheme(), "http" | "https")
        .then(|| url.to_string())
        .filter(|_| url.username().is_empty() && url.password().is_none())
}

fn parse_duration(value: &str) -> Option<u32> {
    if let Ok(seconds) = value.parse::<u32>() {
        return Some(seconds);
    }
    let parts = value
        .split(':')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    match parts.as_slice() {
        [minutes, seconds] if *seconds < 60 => minutes.checked_mul(60)?.checked_add(*seconds),
        [hours, minutes, seconds] if *minutes < 60 && *seconds < 60 => hours
            .checked_mul(3_600)?
            .checked_add(minutes.checked_mul(60)?)
            .and_then(|total| total.checked_add(*seconds)),
        _ => None,
    }
}

fn append_field(
    feed: &mut PodcastRssFeed,
    episode: Option<&mut EpisodeBuilder>,
    stack: &[String],
    value: &str,
) {
    let field = stack.iter().rev().find(|name| {
        matches!(
            name.as_str(),
            "guid"
                | "id"
                | "title"
                | "description"
                | "summary"
                | "pubDate"
                | "published"
                | "updated"
                | "duration"
                | "author"
                | "creator"
                | "subtitle"
        )
    });
    let Some(field) = field.map(String::as_str) else {
        return;
    };
    if let Some(episode) = episode {
        let target = match field {
            "guid" | "id" => &mut episode.guid,
            "title" => &mut episode.title,
            "description" | "summary" => &mut episode.description,
            "pubDate" | "published" | "updated" => &mut episode.published,
            "duration" => &mut episode.duration_text,
            _ => return,
        };
        target.get_or_insert_with(String::new).push_str(value);
    } else {
        let target = match field {
            "title" => Some(&mut feed.title),
            "description" | "subtitle" => feed.description.get_or_insert_with(String::new).into(),
            "author" | "creator" => feed.author.get_or_insert_with(String::new).into(),
            _ => None,
        };
        if let Some(target) = target {
            target.push_str(value);
        }
    }
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::parse_duration;

    #[test]
    fn parses_rss_durations_without_overflow() {
        assert_eq!(parse_duration("3723"), Some(3723));
        assert_eq!(parse_duration("62:03"), Some(3723));
        assert_eq!(parse_duration("01:02:03"), Some(3723));
        assert_eq!(parse_duration("01:99:03"), None);
        assert_eq!(parse_duration("4294967296"), None);
    }
}
