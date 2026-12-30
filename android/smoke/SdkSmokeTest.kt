import com.paintcore.CatalogItemType
import com.paintcore.PaintCoreException
import com.paintcore.PaintCoreSdk
import com.paintcore.PlaybackEvent
import com.paintcore.PlaybackState
import com.paintcore.RepeatMode
import com.sun.net.httpserver.HttpServer
import java.io.File
import java.net.InetSocketAddress
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.json.JSONObject

fun main() = runBlocking {
    val query = "Prueba 🎵"
    val requested = CountDownLatch(1)
    val respond = CountDownLatch(1)
    val fixture = File("tests/fixtures/catalog-featured-search.json")
        .readText().replace("Pégate más", query)
    val server = HttpServer.create(InetSocketAddress("127.0.0.1", 0), 0)
    server.createContext("/youtubei/v1/search") { call ->
        call.use {
            val request = JSONObject(call.requestBody.bufferedReader(Charsets.UTF_8).readText())
            requested.countDown()
            if (request.getString("query") != query || !respond.await(3, TimeUnit.SECONDS)) {
                call.sendResponseHeaders(400, -1)
            } else {
                val bytes = fixture.toByteArray(Charsets.UTF_8)
                call.responseHeaders.set("Content-Type", "application/json; charset=utf-8")
                call.sendResponseHeaders(200, bytes.size.toLong())
                call.responseBody.write(bytes)
            }
        }
    }
    server.start()
    val sdk = PaintCoreSdk("http://127.0.0.1:${server.address.port}", "1.test")
    try {
        val search = async { sdk.searchCatalog(query) }
        withContext(Dispatchers.IO) { check(requested.await(3, TimeUnit.SECONDS)) }
        check(!search.isCompleted)
        respond.countDown()
        val catalog = withTimeout(5_000) { search.await() }
        check(catalog.items.any { it.type == CatalogItemType.Track && it.title == query })

        sdk.openPlayer()
        withTimeout(5_000) { sdk.playbackState.first { it?.state == PlaybackState.Idle } }
        val started = async(start = CoroutineStart.UNDISPATCHED) {
            withTimeout(5_000) { sdk.playbackEvents.first { it is PlaybackEvent.Started } }
        }
        val wav = File("tests/fixtures/tone-after-one-second.wav").absolutePath
        val entry = sdk.playLocalFile(wav, "Kr4EQDVETuA", query)
        check(entry.title == query)
        check((started.await() as PlaybackEvent.Started).entry.id == entry.id)
        sdk.pause()
        sdk.setRepeatMode(RepeatMode.Queue)
        withTimeout(5_000) {
            sdk.playbackState.first { it?.current?.id == entry.id && it.repeatMode == RepeatMode.Queue }
        }
        sdk.closePlayer()
        check(sdk.playbackState.value == null)
    } finally {
        respond.countDown()
        sdk.close()
        server.stop(0)
    }
    val error = runCatching { sdk.searchCatalog(query) }.exceptionOrNull()
    check(error is PaintCoreException && error.code == "closed")
    println("KOTLIN_SDK_SMOKE_OK")
}
