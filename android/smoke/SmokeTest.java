import com.paintcore.NativeBridge;
import java.io.File;

/**
 * End-to-end JVM smoke test verifying the compiled native library loads via JNI,
 * accepts playback commands on a synthetic local WAV file, publishes snapshots and
 * events, rejects commands after close, and releases resources cleanly.
 */
public final class SmokeTest {
    private static void requireContains(String json, String expected, String label) {
        if (json == null || !json.contains(expected)) {
            throw new AssertionError(label + " failed: expected '" + expected + "' in " + json);
        }
    }

    public static void main(String[] args) throws Exception {
        String wavPath = new File("tests/fixtures/tone-after-one-second.wav").getAbsolutePath();
        long handle = NativeBridge.nativeCreate(
                "http://127.0.0.1:1",
                "1.test",
                "es",
                "PE"
        );
        if (handle == 0L) {
            throw new AssertionError("nativeCreate returned 0");
        }

        try {
            String opened = NativeBridge.nativeOpenPlayer(handle);
            requireContains(opened, "\"ok\":true", "openPlayer");

            String play = NativeBridge.nativePlayLocalFile(
                    handle,
                    wavPath,
                    "Kr4EQDVETuA",
                    "Tono Sintético \uD83C\uDFB5",
                    "Paint Test"
            );
            requireContains(play, "\"ok\":true", "playLocalFile");
            requireContains(play, "Kr4EQDVETuA", "playLocalFile videoId");
            requireContains(play, "Tono Sintético \uD83C\uDFB5", "playLocalFile Unicode title");

            String enqueue = NativeBridge.nativeEnqueueLocalFile(
                    handle,
                    wavPath,
                    "lYBUbBu4W08",
                    "Segundo Tono",
                    "Paint Test"
            );
            requireContains(enqueue, "\"ok\":true", "enqueueLocalFile");

            Thread.sleep(200);

            requireContains(NativeBridge.nativePause(handle), "\"ok\":true", "pause");
            requireContains(NativeBridge.nativeSetVolume(handle, 0.5), "\"ok\":true", "setVolume");
            requireContains(NativeBridge.nativeSetPlaybackSpeed(handle, 1.25), "\"ok\":true", "setSpeed");
            requireContains(NativeBridge.nativeSetPreservePitch(handle, true), "\"ok\":true", "setPreservePitch");
            requireContains(NativeBridge.nativeSetNormalization(handle, true), "\"ok\":true", "setNormalization");
            requireContains(NativeBridge.nativeSetEqualizerPreset(handle, "rock"), "\"ok\":true", "setEqPreset");
            requireContains(NativeBridge.nativeSetRepeatMode(handle, "queue"), "\"ok\":true", "setRepeatMode");
            requireContains(NativeBridge.nativeSetShuffle(handle, true), "\"ok\":true", "setShuffle");
            requireContains(NativeBridge.nativeSetCrossfadeMs(handle, 1500), "\"ok\":true", "setCrossfadeMs");

            String snap = NativeBridge.nativeSnapshot(handle);
            requireContains(snap, "\"ok\":true", "snapshot");
            requireContains(snap, "Kr4EQDVETuA", "snapshot current");
            requireContains(snap, "\"repeatMode\":\"queue\"", "snapshot repeatMode");
            requireContains(snap, "\"shuffle\":true", "snapshot shuffle");
            requireContains(snap, "\"equalizerPreset\":\"rock\"", "snapshot eqPreset");
            requireContains(snap, "\"crossfadeMs\":1500", "snapshot crossfadeMs");

            String events = NativeBridge.nativePollEvents(handle);
            requireContains(events, "\"ok\":true", "pollEvents");

            requireContains(NativeBridge.nativeSeekMs(handle, 200), "\"ok\":true", "seekMs");
            requireContains(NativeBridge.nativeResume(handle), "\"ok\":true", "resume");
            requireContains(NativeBridge.nativeSkip(handle), "\"ok\":true", "skip");
            requireContains(NativeBridge.nativeStop(handle), "\"ok\":true", "stop");

            requireContains(NativeBridge.nativeClosePlayer(handle), "\"ok\":true", "closePlayer");
            String afterClose = NativeBridge.nativePause(handle);
            requireContains(afterClose, "\"ok\":false", "pause after closePlayer");

            System.out.println("SMOKE_TEST_OK");
            System.out.println("SNAPSHOT=" + snap);
            System.out.println("EVENTS=" + events);
        } finally {
            NativeBridge.nativeDestroy(handle);
        }
    }
}
