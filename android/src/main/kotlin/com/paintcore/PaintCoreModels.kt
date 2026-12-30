package com.paintcore

import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

enum class SearchCategory(internal val wireValue: String) {
    All("all"),
    Songs("songs"),
    Videos("videos"),
    Artists("artists"),
    Albums("albums"),
    CommunityPlaylists("community_playlists"),
    FeaturedPlaylists("featured_playlists"),
    Podcasts("podcasts"),
    Episodes("episodes"),
}

enum class RepeatMode(internal val wireValue: String) {
    Off("off"),
    Track("track"),
    Queue("queue"),
}

enum class EqualizerPreset(internal val wireValue: String) {
    Flat("flat"),
    BassBoost("bassboost"),
    TrebleBoost("trebleboost"),
    Vocal("vocal"),
    Rock("rock"),
    Pop("pop"),
    Jazz("jazz"),
    Classical("classical"),
    Electronic("electronic"),
    Acoustic("acoustic"),
    /** A custom curve reported by the player. This is a read-only snapshot value. */
    Custom("custom"),
}

enum class PlaybackState {
    Idle,
    Loading,
    Playing,
    Paused,
    Seeking,
    Failed,
}

enum class AudioCodec {
    Aac,
    Opus,
}

enum class CatalogItemType(internal val wireValue: String) {
    Track("track"),
    Artist("artist"),
    Album("album"),
    Playlist("playlist"),
    PodcastShow("podcast_show"),
    PodcastEpisode("podcast_episode"),
    Unknown(""),
}

enum class SessionState(internal val wireValue: String) {
    Anonymous("anonymous"),
    Authenticated("authenticated"),
    Expired("expired"),
}

enum class LibraryKind(internal val wireValue: String) {
    Songs("songs"),
    Albums("albums"),
    Artists("artists"),
    Podcasts("podcasts"),
    Episodes("episodes"),
    UploadedSongs("uploaded_songs"),
}

data class SessionInfo(
    val status: SessionState,
    val accountId: String?,
    val expiresAtEpochMs: Long?,
)

data class SavedPlaylistSummary(
    val browseId: String,
    val title: String,
)

data class TrackPageResult(
    val tracks: List<Track>,
    val continuation: String?,
)

data class HistoryPageResult(
    val tracks: List<Track>,
    val continuation: String?,
)

data class LibraryCollectionItemModel(
    val type: String,
    val id: String,
    val title: String,
    val thumbnails: List<Thumbnail>,
    val track: Track?,
    val artists: List<String>,
    val durationSeconds: Long?,
    val entityId: String?,
)

data class LibraryCollectionResult(
    val kind: LibraryKind,
    val items: List<LibraryCollectionItemModel>,
    val cursorId: Long?,
)

data class PersonalRadioResult(
    val tracks: List<Track>,
    val cursorId: Long?,
)

enum class SuggestedTrackKind {
    Song,
    Video,
}

data class Thumbnail(val url: String, val width: Int?, val height: Int?)

data class TrackSuggestionDetails(
    val kind: SuggestedTrackKind?,
    val playCountText: String?,
)

data class Track(
    val videoId: String,
    val title: String,
    val artists: List<String>,
    val albumTitle: String?,
    val durationSeconds: Long?,
    val thumbnails: List<Thumbnail>,
    val suggestionDetails: TrackSuggestionDetails?,
)

data class SongSearchResult(val tracks: List<Track>, val hasMore: Boolean)

data class CatalogItem(
    val type: CatalogItemType,
    val id: String,
    val title: String,
    val thumbnails: List<Thumbnail>,
    val track: Track?,
    val author: String?,
    val durationSeconds: Long?,
)

data class CatalogSearchResult(
    val items: List<CatalogItem>,
    val hitCount: Int,
    val hasMore: Boolean,
)

data class SearchSuggestions(
    val terms: List<String>,
    val items: List<CatalogItem>,
    val hitCount: Int,
)

data class PublicHomeFeed(val sections: List<PublicHomeSection>)

data class PublicHomeSection(val title: String?, val items: List<CatalogItem>)

data class Album(
    val browseId: String,
    val title: String,
    val artists: List<String>,
    val tracks: List<Track>,
    val thumbnails: List<Thumbnail>,
)

data class AlbumSummary(
    val browseId: String,
    val title: String,
    val artists: List<String>,
    val thumbnails: List<Thumbnail>,
)

data class Artist(
    val browseId: String,
    val title: String,
    val description: String?,
    val topTracks: List<Track>,
    val thumbnails: List<Thumbnail>,
    val albums: List<AlbumSummary> = emptyList(),
)

data class Playlist(
    val playlistId: String,
    val title: String,
    val author: String?,
    val description: String?,
    val tracks: List<Track>,
    val thumbnails: List<Thumbnail>,
    val hasMore: Boolean,
    val continuation: PlaylistContinuation? = null,
)

@JvmInline
value class PlaylistContinuation internal constructor(internal val token: String) {
    override fun toString() = "PlaylistContinuation"
}

data class PlaylistPage(val tracks: List<Track>, val continuation: PlaylistContinuation?)

data class PlaybackEntry(
    val id: Long,
    val videoId: String,
    val title: String?,
    val artists: List<String>,
    val albumTitle: String?,
    val durationSeconds: Long?,
    val thumbnails: List<Thumbnail>,
)

data class PlaybackSnapshot(
    val state: PlaybackState,
    val repeatMode: RepeatMode,
    val shuffle: Boolean,
    val smartShuffle: Boolean,
    val current: PlaybackEntry?,
    val currentAuthorized: Boolean,
    val played: List<PlaybackEntry>,
    val queue: List<PlaybackEntry>,
    val upNext: List<PlaybackEntry>,
    val canGoPrevious: Boolean,
    val positionMs: Long,
    val durationMs: Long?,
    val volume: Double,
    val speed: Double,
    val preservePitch: Boolean,
    val normalizationEnabled: Boolean,
    val loudnessLufs: Double?,
    val crossfadeMs: Long,
    val skipSilence: Boolean,
    val equalizerPreset: EqualizerPreset,
    val activeCodec: AudioCodec?,
    val activeBitrateBps: Long?,
    val waveform: Long? = null,
    val localAudio: Boolean? = null,
)

sealed interface PlaybackEvent {
    data class Started(val entry: PlaybackEntry) : PlaybackEvent
    data class Finished(val entry: PlaybackEntry) : PlaybackEvent
    data class Failed(val entry: PlaybackEntry?, val message: String) : PlaybackEvent
    data class SeekFailed(val entry: PlaybackEntry, val positionMs: Long, val message: String) : PlaybackEvent
    data class PrefetchFailed(val entry: PlaybackEntry, val message: String) : PlaybackEvent
    data class PlaylistFailed(val playlistId: String, val message: String) : PlaybackEvent
    data class AutoplayFailed(val seedVideoId: String, val message: String) : PlaybackEvent
    data class ObservationFailed(val error: PaintCoreException) : PlaybackEvent
    data class Unknown(val type: String) : PlaybackEvent
}

internal object PaintCoreJson {
    fun data(response: String): JSONObject = decode(response) { it }

    fun <T> decode(response: String, parse: (JSONObject) -> T): T =
        decodeEnvelope(response) { parse(it.getJSONObject("data")) }

    fun <T> decodeNullable(response: String, parse: (JSONObject) -> T): T? =
        decodeEnvelope(response) {
            if (it.get("data") == JSONObject.NULL) null else parse(it.getJSONObject("data"))
        }

    private fun <T> decodeEnvelope(response: String, parse: (JSONObject) -> T): T = try {
        val envelope = JSONObject(response)
        if (!envelope.getBoolean("ok")) {
            val error = envelope.getJSONObject("error")
            throw PaintCoreException(error.getString("code"), error.getString("message"))
        }
        parse(envelope)
    } catch (error: JSONException) {
        throw PaintCoreException("invalid_response", "Respuesta JNI inválida: ${error.message}")
    }

    fun songSearch(value: JSONObject) = SongSearchResult(
        tracks = value.objects("tracks", ::track),
        hasMore = value.getBoolean("hasMore"),
    )

    fun catalogSearch(value: JSONObject) = CatalogSearchResult(
        items = value.objects("items", ::catalogItem),
        hitCount = value.getInt("hitCount"),
        hasMore = value.getBoolean("hasMore"),
    )

    fun suggestions(value: JSONObject) = SearchSuggestions(
        terms = value.strings("terms"),
        items = value.objects("items", ::catalogItem),
        hitCount = value.getInt("hitCount"),
    )

    fun publicHomeFeed(value: JSONObject) = PublicHomeFeed(
        sections = value.objects("sections") { section ->
            PublicHomeSection(
                title = section.stringOrNull("title"),
                items = section.objects("items", ::catalogItem),
            )
        },
    )

    fun album(value: JSONObject) = Album(
        browseId = value.getString("browseId"),
        title = value.getString("title"),
        artists = value.strings("artists"),
        tracks = value.objects("tracks", ::track),
        thumbnails = value.objects("thumbnails", ::thumbnail),
    )

    fun artist(value: JSONObject) = Artist(
        browseId = value.getString("browseId"),
        title = value.getString("title"),
        description = value.stringOrNull("description"),
        topTracks = value.objects("topTracks", ::track),
        thumbnails = value.objects("thumbnails", ::thumbnail),
        albums = value.objects("albums") { album ->
            AlbumSummary(
                browseId = album.getString("browseId"),
                title = album.getString("title"),
                artists = album.strings("artists"),
                thumbnails = album.objects("thumbnails", ::thumbnail),
            )
        },
    )

    fun playlist(value: JSONObject) = Playlist(
        playlistId = value.getString("playlistId"),
        title = value.getString("title"),
        author = value.stringOrNull("author"),
        description = value.stringOrNull("description"),
        tracks = value.objects("tracks", ::track),
        thumbnails = value.objects("thumbnails", ::thumbnail),
        hasMore = value.getBoolean("hasMore"),
        continuation = playlistContinuation(value),
    )

    fun playlistPage(value: JSONObject) = PlaylistPage(
        tracks = value.objects("tracks", ::track),
        continuation = playlistContinuation(value),
    )

    private fun playlistContinuation(value: JSONObject): PlaylistContinuation? =
        value.stringOrNull("continuation")?.takeIf(String::isNotBlank)?.let(::PlaylistContinuation)

    fun entry(value: JSONObject) = PlaybackEntry(
        id = value.getLong("id"),
        videoId = value.getString("videoId"),
        title = value.stringOrNull("title"),
        artists = value.strings("artists"),
        albumTitle = value.stringOrNull("albumTitle"),
        durationSeconds = value.longOrNull("durationSeconds"),
        thumbnails = value.objects("thumbnails", ::thumbnail),
    )

    fun snapshot(value: JSONObject) = PlaybackSnapshot(
        state = enumValue<PlaybackState>(value.getString("state")),
        repeatMode = enumValue<RepeatMode>(value.getString("repeatMode")),
        shuffle = value.getBoolean("shuffle"),
        smartShuffle = value.getBoolean("smartShuffle"),
        current = value.optJSONObject("current")?.let(::entry),
        currentAuthorized = value.getBoolean("currentAuthorized"),
        played = value.objects("played", ::entry),
        queue = value.objects("queue", ::entry),
        upNext = value.objects("upNext", ::entry),
        canGoPrevious = value.getBoolean("canGoPrevious"),
        positionMs = value.getLong("positionMs"),
        durationMs = value.longOrNull("durationMs"),
        volume = value.getDouble("volume"),
        speed = value.getDouble("speed"),
        preservePitch = value.getBoolean("preservePitch"),
        normalizationEnabled = value.getBoolean("normalizationEnabled"),
        loudnessLufs = value.nullable("loudnessLufs", value::getDouble),
        crossfadeMs = value.getLong("crossfadeMs"),
        skipSilence = value.getBoolean("skipSilence"),
        equalizerPreset = enumValue<EqualizerPreset>(value.getString("equalizerPreset")),
        activeCodec = value.stringOrNull("activeCodec")?.let { enumValue<AudioCodec>(it) },
        activeBitrateBps = value.longOrNull("activeBitrateBps"),
        waveform = value.longOrNull("waveform"),
        localAudio = value.nullable("localAudio", value::getBoolean),
    )

    fun events(value: JSONObject): List<PlaybackEvent> = value.objects("events", ::event)

    fun sessionInfo(value: JSONObject) = SessionInfo(
        status = enumValue<SessionState>(value.getString("status")),
        accountId = value.stringOrNull("accountId"),
        expiresAtEpochMs = value.longOrNull("expiresAtEpochMs"),
    )

    fun trackPage(value: JSONObject) = TrackPageResult(
        tracks = value.objects("tracks", ::track),
        continuation = value.stringOrNull("continuation"),
    )

    fun savedPlaylists(value: JSONObject): List<SavedPlaylistSummary> =
        value.objects("playlists") { p ->
            SavedPlaylistSummary(
                browseId = p.getString("browseId"),
                title = p.getString("title"),
            )
        }

    fun savedPlaylistSummary(value: JSONObject) = SavedPlaylistSummary(
        browseId = value.getString("browseId"),
        title = value.getString("title"),
    )

    fun historyPage(value: JSONObject) = HistoryPageResult(
        tracks = value.objects("entries") { entry -> track(entry.getJSONObject("track")) },
        continuation = value.stringOrNull("continuation"),
    )

    fun libraryCollection(value: JSONObject): LibraryCollectionResult {
        val kindStr = value.getString("kind")
        val kind = LibraryKind.values().find { it.wireValue == kindStr } ?: LibraryKind.Songs
        return LibraryCollectionResult(
            kind = kind,
            items = value.objects("items") { item ->
                LibraryCollectionItemModel(
                    type = item.getString("type"),
                    id = item.getString("id"),
                    title = item.getString("title"),
                    thumbnails = item.objects("thumbnails", ::thumbnail),
                    track = item.optJSONObject("track")?.let(::track),
                    artists = item.strings("artists"),
                    durationSeconds = item.longOrNull("durationSeconds"),
                    entityId = item.stringOrNull("entityId"),
                )
            },
            cursorId = value.longOrNull("cursorId"),
        )
    }

    fun personalRadio(value: JSONObject) = PersonalRadioResult(
        tracks = value.objects("tracks", ::track),
        cursorId = value.longOrNull("cursorId"),
    )

    private fun event(value: JSONObject): PlaybackEvent = when (val type = value.getString("type")) {
        "started" -> PlaybackEvent.Started(entry(value.getJSONObject("entry")))
        "finished" -> PlaybackEvent.Finished(entry(value.getJSONObject("entry")))
        "failed" -> PlaybackEvent.Failed(
            value.optJSONObject("entry")?.let(::entry),
            value.getString("message"),
        )
        "seek_failed" -> PlaybackEvent.SeekFailed(
            entry(value.getJSONObject("entry")),
            value.getLong("positionMs"),
            value.getString("message"),
        )
        "prefetch_failed" -> PlaybackEvent.PrefetchFailed(
            entry(value.getJSONObject("entry")),
            value.getString("message"),
        )
        "playlist_failed" -> PlaybackEvent.PlaylistFailed(
            value.getString("playlistId"),
            value.getString("message"),
        )
        "autoplay_failed" -> PlaybackEvent.AutoplayFailed(
            value.getString("seedVideoId"),
            value.getString("message"),
        )
        else -> PlaybackEvent.Unknown(type)
    }

    private fun thumbnail(value: JSONObject) = Thumbnail(
        url = value.getString("url"),
        width = value.nullable("width", value::getInt),
        height = value.nullable("height", value::getInt),
    )

    private fun track(value: JSONObject) = Track(
        videoId = value.getString("video_id"),
        title = value.getString("title"),
        artists = value.strings("artists"),
        albumTitle = value.stringOrNull("album_title"),
        durationSeconds = value.longOrNull("duration_seconds"),
        thumbnails = value.objects("thumbnails", ::thumbnail),
        suggestionDetails = value.optJSONObject("suggestion_details")?.let { details ->
            TrackSuggestionDetails(
                kind = details.stringOrNull("kind")?.let { enumValue<SuggestedTrackKind>(it) },
                playCountText = details.stringOrNull("play_count_text"),
            )
        },
    )

    private fun catalogItem(value: JSONObject): CatalogItem {
        val type = value.getString("type")
        return CatalogItem(
            type = CatalogItemType.values().find { it.wireValue == type } ?: CatalogItemType.Unknown,
            id = value.getString("id"),
            title = value.getString("title"),
            thumbnails = value.objects("thumbnails", ::thumbnail),
            track = value.optJSONObject("track")?.let(::track),
            author = value.stringOrNull("author"),
            durationSeconds = value.longOrNull("durationSeconds"),
        )
    }

    private inline fun <reified T : Enum<T>> enumValue(value: String): T =
        enumValues<T>().find { it.name.equals(value, ignoreCase = true) }
            ?: throw JSONException("Valor ${T::class.java.simpleName} inválido: $value")

    private fun <T> JSONObject.nullable(key: String, read: (String) -> T): T? =
        if (isNull(key)) null else read(key)

    private fun JSONObject.stringOrNull(key: String): String? = nullable(key, ::getString)
    private fun JSONObject.longOrNull(key: String): Long? = nullable(key, ::getLong)

    private fun JSONObject.array(key: String): JSONArray? = nullable(key, ::getJSONArray)

    private fun JSONObject.strings(key: String): List<String> =
        array(key)?.let { values -> List(values.length(), values::getString) }.orEmpty()

    private fun <T> JSONObject.objects(key: String, parse: (JSONObject) -> T): List<T> =
        array(key)?.let { values -> List(values.length()) { parse(values.getJSONObject(it)) } }.orEmpty()

    fun versionSwitchOutcome(value: JSONObject) = VersionSwitchResult(
        videoId = value.getString("videoId"),
        positionMs = value.getLong("positionMs"),
        alignmentConfirmed = value.getBoolean("alignmentConfirmed"),
        offsetMs = value.longOrNull("offsetMs"),
    )

    fun lyrics(value: JSONObject) = SongLyricsResult(
        source = value.stringOrNull("source"),
        plainText = value.stringOrNull("plain_text"),
        lines = value.objects("lines", ::lyricLine),
        romanizedLines = value.objects("romanized_lines", ::lyricLine),
        translatedLines = value.objects("translated_lines", ::lyricLine),
        translationLanguage = value.stringOrNull("translation_language"),
    )

    private fun lyricLine(value: JSONObject) = LyricLineModel(
        startMs = value.getLong("start_ms"),
        text = value.getString("text"),
    )
}

data class VersionSwitchResult(
    val videoId: String,
    val positionMs: Long,
    val alignmentConfirmed: Boolean,
    val offsetMs: Long?,
)

data class LyricLineModel(
    val startMs: Long,
    val text: String,
)

data class SongLyricsResult(
    val source: String?,
    val plainText: String?,
    val lines: List<LyricLineModel>,
    val romanizedLines: List<LyricLineModel>,
    val translatedLines: List<LyricLineModel>,
    val translationLanguage: String?,
)
