# Prototipo InnerTube

`paint-core` es una CLI en Rust que construye una búsqueda anónima de canciones de YouTube Music, interpreta la respuesta y solicita una segunda página con `--next`. Cada pista muestra título, artista e ID. La búsqueda consulta también la primera página de videos musicales y lista por separado los enlaces que InnerTube marca como videoclips oficiales. El contrato se estudió en la [revisión fijada de ytm-rs](https://github.com/grapedjuice/ytm-rs/commit/2bd17a5dea4fcb611afb07d4ab36a363de181f63). No requiere YouTube Data API v3, claves de Google Cloud ni una cuenta.

## Demostración local

El comando inicia un servidor simulado, ejecuta la CLI y muestra las dos páginas con datos sintéticos.

```powershell
cargo test --locked --test search_cli prints_results_from_two_pages_and_preserves_accents -- --nocapture
```

Para usar un servidor de pruebas propio, debe escuchar en una dirección loopback y responder a `POST /youtubei/v1/search`. La [respuesta de ejemplo inicial](tests/fixtures/initial.json) y la [continuación](tests/fixtures/next.json) muestran la estructura esperada.

```powershell
cargo run --locked -- search "canción" --base-url http://127.0.0.1:8080 --next
```

## Autocompletado de búsqueda desde GPUI

Reutiliza el mismo `paint_core::Client` del catálogo. `client.search_suggestions("Pégate").await?` consulta InnerTube de forma anónima y devuelve hasta ocho frases en `terms`, junto con las pistas, artistas y álbumes de la respuesta en `hits`. Conserva el orden de YouTube Music y la primera aparición de cada coincidencia. El texto vacío devuelve listas vacías.

En cada cambio del campo, incrementa una revisión local, cancela la tarea anterior y espera unos 200 ms de inactividad. Ejecuta `search_suggestions` en el runtime Tokio de tu cliente y aplica la respuesta en GPUI solo si la revisión sigue vigente. Al confirmar una frase con clic o Enter, ejecuta `search_songs`. Al elegir una pista sugerida, pasa su `video_id` a `PlaybackService::play_by_id`. Los artistas y álbumes incluyen su título e ID para la navegación que implemente tu aplicación.

Las pistas de `SuggestionHit::Track(track)` pueden incluir `track.suggestion_details`. `kind` identifica una canción o un video y `play_count_text` conserva el texto de reproducciones de YouTube Music. En GPUI, combina los campos disponibles con `artists` y `album_title` para mostrar un subtítulo como `Canción · Standly · 550 M reproducciones · Pégate`.

### Portadas de las canciones

`Track::thumbnails` contiene las URLs HTTPS de las imágenes y sus dimensiones en píxeles cuando YouTube Music las informa. Está disponible en búsquedas, sugerencias de pistas y detalles de álbum. Una canción sin imagen propia en el detalle de álbum hereda la portada del álbum. GPUI puede elegir una URL por tamaño y mostrar una portada genérica cuando la lista esté vacía. Las URLs provienen de la misma respuesta de catálogo.

### Resultados y navegación en GPUI

Al confirmar el texto llama a `client.search_catalog(&query, SearchCategory::All)`. Usa `Songs`, `Videos`, `Artists` o `Albums` para las pestañas de la página de resultados. `CatalogSearchPage::hits` conserva el orden de YouTube Music. Si hay `continuation`, pásala junto con la misma categoría a `next_catalog_page` y agrega las nuevas filas al final de la lista.

Para una pantalla con resultados agrupados, muestra `page.featured` cuando exista. Usa `featured.result` para la tarjeta principal y `featured.related` para la lista asociada, por ejemplo «Más de YouTube». Debajo, recorre `page.sections` y muestra el título de cada sección cuando esté presente. Cada `CatalogRow` tiene el `hit` y un `subtitle` localizado que puede incluir vistas, duración o público mensual. Para esta vista consume `featured` y `sections`. Usa `hits` si presentas todos los resultados en una sola lista.

En las sugerencias y en los resultados, muestra las miniaturas de `SuggestionHit::Artist` y `SuggestionHit::Album` con el mismo componente que usas para una pista. Al seleccionar un artista, llama a `client.artist(&browse_id)` y muestra su encabezado, sus pistas destacadas y sus álbumes. Al seleccionar un álbum, llama a `client.album(&browse_id)` y muestra su portada y pistas. Pasa el `video_id` de una pista a `PlaybackService::play_by_id` para escucharla. Mantén el texto, la pestaña y la fila seleccionada en GPUI para recuperar la búsqueda al volver de una ficha.

Para las pestañas de playlists usa `SearchCategory::CommunityPlaylists` y `SearchCategory::FeaturedPlaylists`. Los resultados `SuggestionHit::Playlist` incluyen `playlist_id`, título, autor cuando está disponible y miniaturas. Al seleccionar uno, llama a `client.playlist(&playlist_id)` y muestra sus pistas en el orden recibido. Si devuelve un cursor, llama a `client.next_playlist_page(&cursor)` para añadir las siguientes pistas. La consulta de playlists públicas usa el cliente anónimo del catálogo.

## Métricas HTTP del SDK

`client.request_stats()` devuelve los intentos HTTP completados, las respuestas aceptadas, los tiempos de espera, los límites HTTP 429, otros rechazos HTTP, los fallos de transporte y las respuestas que superan el tamaño permitido. Incluye la latencia total y máxima por instancia. Cada reintento cuenta por separado. Las consultas servidas desde caché quedan fuera del conteo. Las métricas de una respuesta HTTP se registran antes de interpretar el catálogo.

El SDK conserva estos datos en memoria como contadores y duraciones. Puede consultarlos la aplicación local y quedan excluidos los términos de búsqueda, los identificadores de visitante y los cuerpos de respuesta.

`client.diagnostics()` devuelve un informe local versionado. Incluye el total HTTP, el desglose de portada, búsqueda, versiones de pista y detalle de álbum, los errores de interpretación por operación y las estadísticas de caché cuando está activa. Un JSON inválido y una estructura de catálogo incompatible se contabilizan por separado. Las URLs, consultas, cabeceras y cuerpos quedan fuera del informe.

```rust,ignore
let json = serde_json::to_string_pretty(&client.diagnostics())?;
```

En la CLI, agrega `--diagnostics` al comando para obtener el informe en la última línea de stderr. Los resultados siguen en stdout. Una vez iniciado el cliente, el informe se emite aunque falle la consulta y se conserva el código de salida del comando. `web_context_source` indica el origen de la versión activa (`cache`, `homepage` o `null` en modo local). `web_context_refresh_attempted` indica si la CLI intentó recuperarse de una versión guardada incompatible.

La búsqueda de canciones y la de videoclips se ejecutan en paralelo. Las canciones se imprimen al llegar. Si pides `--next`, la página adicional comienza al recibir el cursor, aunque sigan pendientes los videoclips. El informe incluye `operations.songs`, `operations.videos` y `operations.pagination`, además del agregado `operations.search`. `command_elapsed` mide el tiempo transcurrido en la CLI, incluida la inicialización en vivo, y excluye el tiempo de Cargo. `http.total_latency` suma las duraciones de las peticiones aunque se solapen.

```powershell
cargo run --locked -- search "Pégate Más" --live --diagnostics
```

## Caché del catálogo en el SDK

Activa la caché al construir un `Client`. Este ejemplo conserva hasta 64 resultados de búsqueda durante 60 segundos.

```rust
use std::{num::NonZeroUsize, time::Duration};
use paint_core::CatalogCacheConfig;

let client = client.with_catalog_cache(CatalogCacheConfig {
    ttl: Duration::from_secs(60),
    capacity: NonZeroUsize::new(64).unwrap(),
});
```

Cada instancia guarda sus propios resultados de `search_audio_tracks` y `search_official_music_videos`, por consulta y filtro. Al alcanzar el límite, descarta el resultado vigente que lleva más tiempo sin usarse. Las búsquedas paginadas siguen consultando al servidor.

`client.catalog_cache_stats()` informa cuántas consultas se resolvieron desde la caché, cuántas buscaron un resultado que faltaba, cuántas entradas se descartaron por capacidad o vencimiento y cuántas siguen vigentes. `client.clear_catalog_cache()` elimina las entradas vigentes y devuelve el número eliminado. Conserva los contadores y las peticiones pendientes pueden terminar sin volver a guardar sus resultados.

Si varias búsquedas del mismo cliente piden simultáneamente la misma consulta y el mismo filtro, comparten la petición y su resultado, incluso si falla. Los errores se pueden volver a consultar después. Si se cancela la primera búsqueda, otra que siga esperando puede tomar su lugar. Tras vaciar la caché, las búsquedas nuevas empiezan una petición independiente.

### Caché en disco

Para conservar metadatos entre reinicios, usa `with_persistent_catalog_cache` al configurar el cliente. El ejemplo reutiliza `config` de memoria y limita el archivo a 1 MiB.

```rust
let client = client.with_persistent_catalog_cache(
    config,
    "catalog-cache",
    NonZeroUsize::new(1024 * 1024).unwrap(),
)?;
```

El directorio se reserva para una sola instancia del SDK a la vez. El archivo contiene consultas y metadatos del catálogo. El contexto, incluido el identificador de visitante cuando existe, se compara mediante una huella SHA-256. Si cambia, el SDK empieza con la caché vacía y el siguiente guardado actualiza el archivo.

El TTL cuenta desde la búsqueda original y las escrituras reemplazan el archivo de forma atómica. Un archivo dañado se reconstruye al guardar nuevos resultados. Si la versión del archivo es incompatible, el método devuelve un error y conserva el archivo. `clear_catalog_cache()` también elimina el archivo. Los errores posteriores al inicio, al escribir o borrar, se cuentan en `persistence_errors` y el cliente puede seguir trabajando en memoria. El acceso a disco de esta opción es síncrono.

## Búsqueda y detalle de álbum en local

`search-albums` muestra la primera página de álbumes con título, artistas e ID de exploración de YouTube Music. El comando `album` recibe ese ID y muestra sus canciones en el orden de la respuesta. La demostración usa un servidor local con una [respuesta de búsqueda](tests/fixtures/album-search.json) y un [álbum sintético](tests/fixtures/album.json).

```powershell
cargo test --locked --test search_cli opens_an_album_found_by_search -- --nocapture
```

Con un servidor local propio que responda a `POST /youtubei/v1/search` y `POST /youtubei/v1/browse`, usa el ID que emite la búsqueda.

```powershell
cargo run --locked -- search-albums "Álbum de prueba" --base-url http://127.0.0.1:8080
cargo run --locked -- album MPREbTestAlbum --base-url http://127.0.0.1:8080
```

## Modo en vivo

Con `--live`, la CLI guarda la versión del cliente durante 30 minutos. Si falta, vence o el archivo no se puede leer, consulta la portada de YouTube Music. Si una operación indica incompatibilidad con la versión guardada, las búsquedas simultáneas comparten una actualización desde la portada y cada operación afectada se reintenta una vez. Si se agota el tiempo al leer la portada o al consultar una pista con `track`, el cliente conserva su reintento por tiempo de espera.

En Windows, el archivo se guarda en `%LOCALAPPDATA%\paint-core\web-client-version.json`. `PAINT_CORE_CACHE_DIR` permite elegir otro directorio. El archivo solo contiene la versión del cliente, la fecha de guardado y la versión del esquema. El identificador de visitante, detectado en la portada o proporcionado mediante `INNERTUBE_VISITOR_DATA`, se usa en memoria durante el comando.

Los valores iniciales de idioma y región son `es` y `PE`, ajustables mediante `--language` y `--region`. La detección se ha probado con un servidor local. YouTube requiere permiso expreso para probar una API no documentada en vivo. [Políticas de YouTube](https://developers.google.com/youtube/terms/developer-policies)

```powershell
cargo run --locked -- search "canción" --live --next
```

## Versiones de audio y video

`Client::track_versions` consulta los metadatos del audio y el videoclip. Desde Rust, `TrackVersions::resolve_playback` devuelve la versión seleccionada o su contraparte vinculada, con la posición correspondiente cuando se solicita. Si falta la sincronización, devuelve un error al pedir un cambio de versión con una posición específica. Esta operación solo prepara el destino de reproducción.

`track` recibe un ID o un enlace de YouTube Music de una pista de audio o de un videoclip y consulta el panel `next` de InnerTube. Si InnerTube vincula ambos IDs, presenta las opciones **Canción** y **Video**, en ese orden. Los enlaces abren YouTube Music y conservan el ID de cada versión.

Si InnerTube devuelve una sola versión, la CLI busca la otra por título y artistas. Muestra **Canción candidata** o **Video candidato** cuando puede elegir una coincidencia fuerte por título, créditos, edición y duración. Para el videoclip exige la clasificación oficial de InnerTube. Si dos versiones siguen siendo igual de plausibles o faltan datos para compararlas, muestra la versión seleccionada.

`track --live` reutiliza durante diez minutos hasta 32 resultados de búsqueda de candidatas en el subdirectorio `track-catalog` de la caché local. `--diagnostics` muestra las consultas atendidas por la caché en `catalog_cache.hits`. Cada comando consulta primero `next` para comprobar si InnerTube vincula directamente las dos versiones.

```powershell
cargo run --locked -- track Ob9dl7Sy2Cg --live
```

Si pegas un enlace de YouTube Music, ponlo entre comillas. Si incluye una marca `t`, la CLI usa ese tiempo. La opción `--at` tiene prioridad sobre la marca del enlace.

```powershell
cargo run --locked -- track "https://music.youtube.com/watch?v=Ob9dl7Sy2Cg&t=64" --live
```

Para continuar desde una posición de la versión seleccionada, indica segundos o `m:ss` con `--at`. La CLI usa el primer segmento de `segmentMap` cuando InnerTube vincula las versiones y devuelve el mapa. Si falta el mapa, conserva el mismo segundo en la otra versión vinculada o candidata e indica que el desfase está sin confirmar. Si la posición supera la duración conocida de la otra versión, solo se puede abrir la versión seleccionada en esa posición.

Para el par de «Billie Jean» (`Kr4EQDVETuA` y `Zi_XLOBDo_Y`), la CLI puede usar un desfase medido de aproximadamente `+1,5 s` del audio al video cuando falta `segmentMap`. Los enlaces usan segundos enteros, por lo que el ajuste se redondea a `+2 s` hacia el video y `−2 s` hacia el audio. La CLI indica cuando usa esta estimación.

```powershell
cargo run --locked -- track Ob9dl7Sy2Cg --live --at 1:00
```

Usa `--open song` o `--open video` para imprimir el enlace y abrirlo en el navegador predeterminado. Puedes abrir la otra versión desde el principio omitiendo `--at` y usando un ID o un enlace sin `t`. Con una posición de inicio, la CLI aplica las reglas de sincronización anteriores.

```powershell
cargo run --locked -- track Ob9dl7Sy2Cg --live --at 1:00 --open video
```

La prueba con servidor local cubre la relación en ambos sentidos y el caso de una pista sin contraparte.

```powershell
cargo test --locked --test search_cli shows_only_versions_that_innertube_links_to_the_selected_id
```

## Reproducción nativa de audio local

### Reproducir IDs de YouTube Music

La opción `native-youtube` añade `play`. Consulta `player` de InnerTube de forma anónima y reproduce el AAC mediante la salida nativa. `--preview` reproduce hasta tres segundos desde el inicio. Omite `--preview` para reproducir la pista completa desde el inicio o desde `--at`.

```powershell
cargo run --locked --features native-youtube -- play Kr4EQDVETuA --live --preview
cargo run --locked --features native-youtube -- play Kr4EQDVETuA --live --at 1:24
```

El comando mantiene el AAC codificado en memoria y decodifica las muestras a medida que se reproducen. La reproducción completa requiere una fuente AAC directa con hasta 16 MiB. Si InnerTube rechaza el acceso anónimo o la fuente queda incompleta, el comando informa el error. Puedes salir con Ctrl+C.

Para formar una cola, escribe varios IDs o enlaces. La CLI reproduce en el orden indicado, mantiene abierta una sola salida de audio y prepara una pista por adelantado. Si la siguiente pista está lista a tiempo, se encola antes de que termine la actual. `--at` fija la posición inicial de la primera pista, y `--preview` reproduce hasta tres segundos de cada entrada. Si una pista falla, la CLI informa cuál fue, continúa con las demás y devuelve código de error al terminar. Un fallo del dispositivo de salida detiene la cola.

```powershell
cargo run --locked --features native-youtube -- play Kr4EQDVETuA lYBUbBu4W08 --live --preview
```

### Usar la reproducción desde GPUI

Activa la feature `native-youtube` en la dependencia `paint-core`. `PlaybackService` abre una salida de audio y ejecuta el trabajo de red y decodificación en segundo plano, con la sesión anónima de InnerTube.

El servicio inicia el AAC por rangos HTTP. El primer bloque es de hasta 64 KiB. Android usa bloques posteriores de hasta 96 KiB y conserva hasta 12 MiB de audio comprimido por fuente activa, manteniendo el bloque inicial para el índice y los metadatos. El escritorio conserva bloques de hasta 256 KiB. Después del arranque, Android precarga hasta cinco bloques por delante y reserva capacidad para el rango que solicita el decodificador. La ventana PCM conserva sus límites de 12 segundos por delante y 8 segundos de historial.

Resolver la fuente reutiliza las conexiones HTTP y la URL firmada cuando sigue vigente, por un máximo de diez minutos. Las entradas autenticadas pertenecen al cliente de una activación concreta y se descartan al vencer o revocarse. La siguiente pista de la cola se prepara en segundo plano cuando la actual está lista. Saltar a una posición vuelve a usar los bloques comprimidos de la pista activa y cancela el lector del salto anterior.

```rust,ignore
use paint_core::playback_service::PlaybackService;

let player = PlaybackService::open_default().await?;
let mut state = player.subscribe();
let mut events = player.subscribe_events();
player.play_by_id("Kr4EQDVETuA").await?;
player.enqueue("lYBUbBu4W08").await?;
```

Conserva un `PlaybackService` en el estado de la aplicación. Escucha `state.changed().await` y `events.recv().await` en tareas de GPUI para actualizar la vista. `snapshot()` y `subscribe()` exponen la pista actual, cola, posición, duración y estado. Los eventos `Started`, `Finished` y `Failed` identifican la entrada afectada cuando existe. Una suscripción a eventos rezagada puede recuperar el estado actual con `snapshot()`.

Muestra **Ya reproducidas** con `snapshot.played` en orden de reproducción, **Sonando ahora** con `snapshot.current` y **A continuación** con `snapshot.up_next`. Las entradas repetidas se conservan en cada posición. Al usar **Anterior**, la pista a la que vuelves pasa de **Ya reproducidas** a **Sonando ahora**. Las playlists y recomendaciones conservan sus metadatos en `PlaybackEntry::track`. Si ya dispones de un `Track` del catálogo, usa `play_track`, `enqueue_track` o `play_track_next` para conservar también sus metadatos.

Los controles `pause`, `resume`, `seek`, `skip`, `previous` y `stop` son asíncronos. Usa `seek_entry`, `skip_entry` y `previous_entry` con el `id` de la entrada visible para evitar aplicar un clic atrasado a otra pista. La búsqueda de posición requiere que la pista esté cargada. `stop` conserva las pistas manuales pendientes y `resume` reanuda la cola. `play_by_id` confirma que la sesión aceptó el ID. `Started` indica que comenzó la salida de muestras.

Conecta **Siguiente** a `player.skip_entry(current.id)` y **Anterior** a `player.previous_entry(current.id)`. Si la cola se agotó, `player.previous()` vuelve a la última pista de la sesión. Usa `snapshot.can_go_previous` para habilitar el botón. **Anterior** inicia la pista desde el principio y conserva la pausa. La pista desplazada vuelve a **A continuación** en su posición, con el mismo ID. Ambos controles recorren el mix activo y conservan su continuación.

Los saltos a muestras que aún están en el búfer PCM se aplican directamente. Si el destino queda fuera del búfer, el reproductor conserva el audio del tramo actual mientras prepara la nueva posición. Cuando el MP4 incluye un índice de segmentos, el SDK usa ese índice para priorizar la descarga del destino. El estado `Seeking` señala la espera y un salto nuevo sustituye al pendiente. Si la sesión estaba en pausa, sigue pausada tras el salto.

Comparte el cliente de catálogo mediante `Arc<Client>`. En la ficha de GPUI, conecta **Reproducir playlist** a `player.play_playlist(Arc::clone(&client), &playlist_id)` para reemplazar la cola e iniciar la lista. Conecta **Añadir a la cola** a `player.enqueue_playlist(Arc::clone(&client), &playlist_id)` para agregarla al final. Si la sesión está detenida, `resume()` inicia la cola.

El servicio carga las páginas a medida que se acerca al final de las pistas disponibles. Suscríbete al estado para mostrar las nuevas pistas y usa `pending_playlists` como indicador de listas con páginas pendientes. `PlaylistFailed` informa de un fallo de carga y la sesión conserva las pistas ya disponibles. Las canciones repetidas conservan su posición y cada una tiene un ID de entrada propio.

Para **Reproducir a continuación**, llama a `player.play_next(&video_id)` en el menú de una canción o a `player.play_playlist_next(Arc::clone(&client), &playlist_id)` en el de una playlist. La opción conserva la pista activa y coloca la selección delante de la cola pendiente. Si la siguiente pista ya está preparada, recupera su posición después de la nueva selección. La playlist conserva ese lugar al cargar sus demás páginas. Si la sesión está inactiva, comienza a reproducir la selección.

Para editar la cola en GPUI, usa `PlaybackEntry::id` de la fila que muestra `snapshot.queue`. **Quitar** llama a `player.remove_queued(id)`. **Subir**, **Bajar** y arrastrar usan `player.move_queued(id, Some(id_destino))` para insertar antes de otra fila o `player.move_queued(id, None)` para mover al final. Para bajar una posición, usa como destino la fila posterior a la que se quiere sobrepasar. Actualiza la vista con `player.subscribe()`. Si la entrada o su destino ya pasaron a reproducción, el comando devuelve `QueueEntryUnavailable`.

Para el botón **Repetir**, importa `RepeatMode` desde `paint_core::playback_service` y llama a `player.set_repeat_mode(mode)`. Los modos son `Off`, `Track` y `Queue`. Lee `snapshot.repeat_mode` desde la misma suscripción de reproducción para mostrar el modo activo. **Siguiente** avanza también con `Track` activo. `Queue` inicia otro ciclo cuando se agota la cola, incluidas las páginas pendientes de una playlist. Detener o elegir una nueva reproducción reinicia el ciclo.

Conecta **Aleatorio** a `player.set_shuffle(enabled)` y muestra su estado con `snapshot.shuffle`. Mientras `snapshot.shuffle_preparing` esté activo, el SDK está cargando páginas de playlists para incluir todas sus pistas en la mezcla. La pista actual sigue sonando. La descarga de audio sigue a cargo del reproductor conforme selecciona cada pista. Al desactivar Aleatorio se recupera el orden de las pistas que quedan pendientes.

Para **Reproducción automática**, llama a `player.set_autoplay(Some(Arc::clone(&client)))` al encender el interruptor y a `player.set_autoplay(None)` al apagarlo. El ajuste empieza apagado en cada sesión. En **A continuación**, usa `snapshot.up_next` para mostrar el orden efectivo, incluidas las pistas recuperadas con **Anterior**. Usa `snapshot.queue` al editar la cola manual. Cada recomendación incluye título, artistas y las portadas disponibles en `PlaybackEntry::track`. `snapshot.autoplay_loading` indica que el SDK está solicitando recomendaciones. El mix se genera con la canción inicial y el servicio pide más pistas cuando quedan pocas. La cola manual y los modos de repetición tienen prioridad sobre las recomendaciones nuevas. El evento `AutoplayFailed` permite informar de un fallo del mix mientras la reproducción disponible continúa.

#### Fuentes autorizadas en `PlaybackService`

El reproductor nativo puede recibir fuentes autorizadas ligadas a una activación de `SessionManager` sin dejar de admitir reproducción anónima y offline. El inicio de sesión y la obtención de credenciales siguen a cargo de la aplicación consumidora.

- Crea `AuthorizedMedia::from_bytes(...)`, `AuthorizedMedia::from_shared_bytes(...)` o `AuthorizedMedia::from_file(ruta)`.
- Asóciala al `SessionLease` vigente con `AuthorizedServiceSource::new`, `AuthorizedServiceSource::from_track` o `AuthorizedServiceSource::resolve` (que valida la vigencia antes y después de invocar al proveedor).
- Reprodúcela o agrégala a la cola con `play_authorized`, `enqueue_authorized` o `play_authorized_next`, pasando `&sessions`.
- Si la sesión vence o se revoca después, el servicio rechaza la instalación, el `seek`, la repetición y volver mediante `previous` sobre esa entrada. `snapshot.current_authorized` indica si la pista activa está ligada a una sesión autorizada.
- En modo offline (`PlaybackService::open_offline`), `play_authorized`, `enqueue_authorized` y `play_authorized_next` devuelven `PlaybackServiceError::OfflineUnavailable`.

#### Ajustes de audio, transiciones y formatos en `PlaybackService`

`PlaybackService` expone los controles de audio compatibles con streaming y los refleja en `PlaybackServiceSnapshot`:

- **Ecualizador** (`set_equalizer(EqualizerSettings)`, `set_equalizer_10(Equalizer10Settings)`, `set_equalizer_preset(EqualizerPreset)`): 3 bandas compatibles y 10 bandas ISO con presets integrados, aplicados en tiempo real sin desplazar la pista activa.
- **Velocidad y conservación de tono** (`set_playback_speed(f32)` / `set_preserve_pitch(bool)`): de `0.5×` a `2.0×` en tiempo real. Con `preserve_pitch` activo usa WSOLA en streaming para audio mono/estéreo de 8–48 kHz; fuera de ese rango cae automáticamente al remuestreo con cambio de tono.
- **Temporizador de apagado** (`set_sleep_timer(Duration)`, `cancel_sleep_timer()` / `snapshot.sleep_timer_remaining()`): sigue corriendo en pausa, se cancela con `stop()`, `Duration::ZERO` detiene de inmediato y al vencer detiene la reproducción conservando la cola pendiente.
- **Normalización** (`set_normalization(bool)` / `snapshot.normalization_enabled()` / `snapshot.track_loudness_lufs()`): usa EBU R128 hacia **−14 LUFS** (hasta +12 dB de ganancia y techo de pico **−1 dBFS**). En WAV locales/offline mide antes de reproducir; en streams AAC progresivos normaliza suavemente en tiempo real con `StreamingNormalizer`.
- **Crossfade real** (`set_crossfade(Duration)`): de 0 a 12 segundos conectado directamente al mezclador de `PlaybackService`. Baja la pista saliente mientras sube la entrante alineadas con pausa y volumen. `skip` y `stop` siguen siendo instantáneos y no aplica en `RepeatMode::Track`.
- **Salto de silencio final, repetición A–B y aleatorio inteligente**: `set_skip_silence(bool)`, `set_ab_repeat(Option<AbRepeat>)` y `set_smart_shuffle(bool)`.
- **Calidad y códec**. `set_audio_quality(AudioQuality)` y `set_preferred_codec(Option<AudioCodec>)` controlan la selección de la fuente. El decodificador integrado puede iniciar AAC u Opus por rangos HTTP. Si falla la preparación inicial, el servicio prueba una vez el otro códec disponible para la misma pista y conserva la cola si ambos fallan. La resolución guarda el formato alternativo cuando la respuesta ya lo ofrece. `set_opus_decoder` permite sustituir el decodificador o desactivar Opus. `PlaybackServiceSnapshot` indica el códec y el bitrate de la fuente abierta.
- **Cambio entre canción y videoclip**: `switch_version(&TrackVersions)` conserva pausa, cola y ajustes, devolviendo `VersionSwitchOutcome` con `alignment_confirmed`.
- **Exportación offline con metadatos incrustados**: `OfflineMediaStore::export_collection(...)` verifica la integridad con `read_verified` e incrusta etiquetas en WAV, MP3 y Ogg Opus. También genera `.lrc`, portada y `metadata.json` cuando están disponibles. Con `local-playback` (incluida en `native-youtube`), el core convierte entradas mono o estéreo compatibles a Opus y MP3 en el propio proceso. Un `AudioTranscoder` personalizado tiene prioridad. Sin `local-playback`, puedes suministrar un conversor o usar `ffmpeg` en `PATH`.

## SDK Android (Kotlin / Jetpack Compose)

`paint-core` compila como `rlib` y `cdylib` (`libpaint_core.so`). La [capa JNI](src/android_sdk.rs) intercambia sobres JSON con el wrapper Kotlin, que los convierte en modelos tipados o en `PaintCoreException`. La API Rust sigue disponible para GPUI.

### Generar el SDK para `arm64-v8a`

```powershell
powershell -ExecutionPolicy Bypass -File scripts/build-android.ps1 -Abi arm64-v8a
```

(En shells sin `link.exe` en `PATH`, ejecuta primero `vcvars64.bat` de Visual Studio para compilar los `build.rs` del host.)

El script deja en `android/dist/`:
- `jniLibs/arm64-v8a/libpaint_core.so` — biblioteca nativa compilada con `--locked --offline --features native-youtube`.
- `java/com/paintcore/NativeBridge.java` — declaraciones `native` de JNI (`System.loadLibrary("paint_core")`).
- `kotlin/com/paintcore/PaintCoreSdk.kt` y `PaintCoreModels.kt` — API asíncrona y modelos de Kotlin.

Copia esos archivos Java y Kotlin en los directorios de código fuente de la app, y `jniLibs` en `app/src/main/jniLibs`. Agrega `kotlinx-coroutines-core` a las dependencias de la app. El wrapper se verificó con la versión `1.10.2`.

```kotlin
dependencies {
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.2")
}
```

### APIs expuestas a Kotlin

- **Ciclo de vida:** `openPlayer()`, `openOfflinePlayer(dir, maxBytes)`, `closePlayer()`, `close()`.
- **Catálogo:** `searchSongs(query)`, `searchCatalog(query, category)`, `searchSuggestions(prefix)`, `album(browseId)`, `artist(browseId)`, `playlist(playlistId)`.
- **Reproducción local y remota:** `playLocalFile(...)`, `enqueueLocalFile(...)`, `playById(id)`, `enqueue(id)`, `playNext(id)`, `removeQueued(entryId)`, `moveQueued(entryId, beforeEntryId)`, `pause()`, `resume()`, `stop()`, `skip()`, `previous()`, `seekMs(positionMs)`.
- **Ajustes de audio:** `setVolume`, `setRepeatMode`, `setShuffle`, `setPlaybackSpeed`, `setPreservePitch`, `setNormalization`, `setEqualizerPreset`, `setCrossfadeMs`.
- **Estado y eventos.** `playbackState` es un `StateFlow<PlaybackSnapshot?>` que conserva el último estado del reproductor. `playbackEvents` es un `SharedFlow<PlaybackEvent>` para los colectores que están activos. `snapshot()` obtiene una lectura bajo demanda.

Los comandos del SDK son `suspend` y ejecutan JNI en `Dispatchers.IO`. La búsqueda devuelve modelos como `CatalogSearchResult`, y los comandos que seleccionan o encolan una pista devuelven `PlaybackEntry`. Usa `SearchCategory`, `RepeatMode` y `EqualizerPreset` para configurar las opciones. Atrapa `PaintCoreException` para leer el código y el mensaje del error.

`seekMs` acepta una nueva posición y la confirma en `playbackState` cuando el reproductor la prepara. Una solicitud más reciente sustituye a una pendiente. `PlaybackEvent.SeekFailed` incluye la pista, la posición solicitada en milisegundos y el detalle del error. La pista actual permanece seleccionada. `PlaybackEvent.PrefetchFailed` identifica un fallo al preparar otra pista. `PlaybackEvent.Failed` informa de un fallo de reproducción y `Finished` de una finalización natural.

Esta API sustituye las respuestas JSON y `subscribe(...)` del wrapper anterior. Abre y cierra el reproductor desde una corrutina. `closePlayer()` libera la salida de audio y detiene la observación. `close()` libera también el SDK nativo y espera a que terminen las llamadas JNI que ya estén en curso.

### Prueba de humo JVM

Con `paint_core.dll` compilado (`cargo build --locked --offline --features native-youtube --lib`):

```powershell
javac -d target/smoke android/src/main/java/com/paintcore/NativeBridge.java android/smoke/SmokeTest.java
java -Djava.library.path=target/debug -cp target/smoke SmokeTest
```

`android/smoke/SdkSmokeTest.kt` verifica el wrapper Kotlin con un servidor local y audio sintético. Para compilarlo en la JVM, agrega al classpath de `kotlinc` las clases compiladas de `NativeBridge.java`, `kotlinx-coroutines-core-jvm` y el JAR de `org.json`. Ejecuta `SdkSmokeTestKt` con esas dependencias y `target/debug` en `java.library.path`. Android aporta `org.json` como parte de la plataforma.

### Reproducir WAV locales

Activa la característica `local-playback` para usar `PlaybackSession` desde Rust. Esta primera versión reproduce archivos WAV a través de la salida predeterminada del sistema. Admite una cola, pausa, reanudación, salto a la siguiente pista y detención. La sesión expone el estado, la duración y la posición. El código consumidor llama a `update()` para avanzar al terminar cada pista.

`session.set_volume(0.5)?` aplica la mitad de la amplitud a la salida de la sesión. El rango va de `0.0` (silencio) a `1.0` (amplitud original). El ajuste se conserva al cambiar de pista o de posición.

La sesión decodifica cada WAV antes de enviarlo al dispositivo predeterminado y admite hasta 64 MiB de muestras por pista. Si la salida se desconecta o el sistema invalida el flujo, el estado pasa a `Faulted` y `update()` devuelve el error. Para volver a reproducir, crea una sesión nueva.

```rust,no_run
use paint_core::session::{PlaybackSession, PlaybackState};
use std::{thread, time::Duration};

let mut session = PlaybackSession::open_default()?;
session.enqueue("primera.wav");
session.enqueue("segunda.wav");
session.play()?;

loop {
    let ended = session.state() == PlaybackState::Ended;
    if !session.update()? && ended {
        break;
    }
    thread::sleep(Duration::from_millis(20));
}
# Ok::<(), paint_core::session::LocalPlaybackError>(())
```

Para oír el tono de prueba por la salida predeterminada, ejecuta el ejemplo. También puedes pasar uno o más archivos WAV después de `--`.

```powershell
cargo run --locked --features local-playback --example play_local
```

Las pruebas reproducen un WAV sintético en memoria y comprueban la cola y la respuesta ante un fallo de salida simulado.

```powershell
cargo test --locked --features local-playback --lib session_tests
```

## Fuentes WAV remotas

Desde Rust, usa `RemoteWav::fetch(url).await?` con una URL directa que tengas autorización para usar. Después llama a `session.enqueue_remote(&wav)?`. Puedes agregar una pista remota si hay menos de dos remotas pendientes. En repetición de cola, la pista remota que ya estaba sonando puede volver al final aunque haya dos esperando. `current_source()` distingue el audio remoto de los archivos locales.

La descarga tiene un plazo de 15 segundos y admite hasta 32 MiB. El motor decodifica el WAV antes de encolarlo y limita las muestras a 64 MiB por pista. Admite audio mono o estéreo entre 8 y 192 kHz con una frecuencia compatible con la salida. Acepta HTTPS y, para pruebas, HTTP con una dirección IP de loopback. Las solicitudes se hacen sin cookies y sin seguir redirecciones.

```powershell
cargo test --locked --features local-playback --lib remote_wav
```

## Del catálogo a la sesión

`PlaybackSession::play_target` recibe el destino de `TrackVersions::resolve_playback`. El consumidor asocia el ID exacto de la versión con un WAV autorizado. Puede entregar una ruta local o un `RemoteWav` ya preparado.

```rust,ignore
use paint_core::{session::AuthorizedWav, TrackVersionKind};
use std::path::Path;

let target = versions.resolve_playback(TrackVersionKind::Audio, Some(60))?;
session.play_target(target, |id| {
    (id == catalog_id).then_some(AuthorizedWav::Local(Path::new("pista.wav")))
})?;
```

La sesión abre la fuente en la posición resuelta y mantiene la cola pendiente. Si el proveedor carece de una fuente para ese ID o el tiempo queda fuera del WAV, la pista en curso se conserva.

Para cambiar a la otra versión durante la reproducción, llama a `session.switch_version(&versions, resolver)?`. `versions.selected` debe identificar la pista en curso y la contraparte debe incluir un desfase firmado en milisegundos. El resolver recibe el ID de la otra versión y devuelve su WAV autorizado.

El cambio aplica el desfase a la posición actual, conserva la pausa y la cola, y cuenta como la misma selección en el historial. Si la fuente falla o la posición queda fuera del WAV de destino, la sesión conserva la pista en curso. Para volver, pasa la relación inversa con la versión activa como `selected`.

Para precargar la contraparte, crea una solicitud con `session.request_version_switch(&versions)?` y llama a `request.resolve(proveedor).await?` fuera de la sesión. El proveedor recibe el ID exacto y devuelve un `RemoteWav` preparado. Cuando esté listo, `session.switch_prepared_version(&preparada)?` calcula el salto desde la posición actual. Detener la sesión, iniciar una selección explícita o cambiar de versión invalida la precarga. Pausar, saltar a otro segundo o repetir automáticamente la pista activa la mantiene vigente.

```powershell
cargo run --locked --features local-playback --example switch_versions
cargo test --locked --features local-playback --lib switches_local_versions_in_both_directions_with_the_same_playback_session
cargo test --locked --features local-playback --lib prepared_version_
```

La demostración genera dos WAV con los mismos tonos y añade dos segundos de silencio al segundo WAV. En la consola, escribe `v` y pulsa Entrar para alternar las versiones. `p` pausa o reanuda, `s` muestra la posición y `q` sale. Prueba con `p`, `v`, `v` para ver el ajuste exacto en ambos sentidos con la reproducción en pausa.

También puedes pasar dos rutas de WAV y un desfase entero en milisegundos. Resta el tiempo del audio al tiempo del mismo punto en el video. Usa un valor negativo si ese punto llega antes en el video. El ejemplo usa archivos locales de hasta 32 MiB por WAV.

```powershell
cargo run --locked --features local-playback --example switch_versions -- "tests/fixtures/tone.wav" "tests/fixtures/tone-after-one-second.wav" 1000
```

Sustituye las rutas para probar tus archivos. Si el tiempo ajustado se sale del WAV de destino, la demo conserva la versión activa y permite intentar el cambio desde otra posición.

Para preparar una fuente asíncrona, llama a `PreparedPlayback::resolve(target, proveedor).await?`. El proveedor recibe el ID y devuelve un `RemoteWav` obtenido mediante una URL directa autorizada o mediante bytes WAV de su propio transporte. La preparación puede ejecutarse mientras se usa la sesión. Llama a `session.play_prepared(&preparada)?` cuando esa versión siga siendo la que quieres reproducir.

La revisión fijada de `ytm-rs` separa la resolución de la fuente, el búfer HTTP y el hilo de salida. En `paint-core` la fuente autorizada llega desde el consumidor del SDK y el transporte WAV actual prepara la pista completa antes de reproducir. [Resolución de fuente](https://github.com/grapedjuice/ytm-rs/blob/2bd17a5dea4fcb611afb07d4ab36a363de181f63/src/backend.rs#L2845-L2849) · [Búfer HTTP](https://github.com/grapedjuice/ytm-rs/blob/2bd17a5dea4fcb611afb07d4ab36a363de181f63/src/stream.rs#L1-L11) · [Salida de audio](https://github.com/grapedjuice/ytm-rs/blob/2bd17a5dea4fcb611afb07d4ab36a363de181f63/src/audio.rs#L1-L13)

En `ytm-rs`, el inicio de sesión se realiza en la WebView de su aplicación. El SDK deja la autorización en el proveedor y recibe únicamente la fuente WAV preparada. [Inicio de sesión de ytm-rs](https://github.com/grapedjuice/ytm-rs/blob/2bd17a5dea4fcb611afb07d4ab36a363de181f63/src/login.rs#L1-L9)

Con una pista cargada puedes cambiar su posición con `session.seek(Duration::from_millis(500))?`. El salto usa las muestras que ya están en memoria y mantiene la cola y el estado de pausa. La posición se ajusta a un cuadro de audio reproducible. El dispositivo puede terminar de emitir muestras que ya tenía en su búfer.

Si el dispositivo falla y el estado pasa a `Faulted`, llama a `session.recover_default_output()?` para reabrir la salida predeterminada. Usa la última posición conocida de la pista con el volumen y la pausa previos. Si falla el intento, la sesión conserva la pista y la cola para reintentar. El método devuelve `false` cuando la salida está sana.

`PlaybackSession::output_devices()?` lista las salidas del backend predeterminado con identificador, nombre e indicador de salida predeterminada. Usa `PlaybackSession::open_on_device(&device.id)?` al crear la sesión o `session.select_output_device(Some(&device.id))?` para cambiarla en curso. `session.select_output_device(None)?` vuelve a la salida predeterminada del sistema. El cambio conserva la cola y retoma la pista desde la última posición conocida, con la pausa previa.

Con `session.set_repeat_mode(RepeatMode::Track)`, la pista vuelve al principio cuando termina y la aplicación llama a `update()` o `play()`. La cola y el historial se conservan. `skip()` sigue avanzando a la siguiente pista y `RepeatMode::Off` desactiva la repetición. Si la autorización de una pista venció o se revocó, el motor avanza por la cola.

Con `RepeatMode::Queue`, cada pista iniciada desde la cola vuelve al final cuando avanza la reproducción, incluso con `skip()`. Si solo queda esa pista, el motor la repite. Una pista iniciada directamente queda fuera de la rotación. Al desactivar el modo, las pistas ya pendientes se reproducen una vez en el orden que tengan en ese momento.

`session.pending_tracks()` muestra la cola pendiente con un identificador por entrada, aunque el mismo WAV aparezca varias veces. Usa `session.remove_queued(id)` para quitar esa entrada concreta. La pista activa y las demás entradas se conservan. En modo aleatorio, la lista muestra el orden guardado de la cola. Si una entrada descartada se estaba precargando, su resultado se descarta al terminar la decodificación.

`session.move_queued_before(id, Some(otro_id))` coloca una entrada delante de otra. Pasa `None` para enviarla al final. Si alguno de los identificadores ya salió de la cola, el método devuelve `false` y conserva el orden anterior. Si cambia la primera entrada, se descarta su precarga anterior. Con el modo aleatorio activado, un cambio de orden inicia una ronda nueva.

`session.play_queued(id)?` inicia la entrada indicada y mantiene el orden de las demás pistas pendientes. El campo `queue_entry_id` de `playback_snapshot()` identifica la entrada que está sonando. Si el identificador ya salió de la cola, el método devuelve `false`. Si falla la carga de la entrada elegida, se retira esa entrada y se conserva la pista en curso.

`session.previous()?` vuelve al inicio de la última pista, conservando la pausa. El siguiente avance retoma la pista que quedó interrumpida desde su última posición conocida. El motor conserva un solo paso atrás. `stop()` borra ese paso y mantiene la cola. El historial de catálogo actualiza la entrada existente al volver a reproducirla. El audio de una cuenta se puede volver a iniciar mientras su autorización siga vigente.

Llama a `session.prefetch_next()?` durante la reproducción para decodificar en segundo plano la primera pista pendiente cuando es un WAV local. La precarga es opcional, admite un archivo a la vez y se inicia únicamente con el orden secuencial. Las pistas remotas ya entran decodificadas. Si la decodificación sigue en curso al avanzar, el motor espera el resultado. Si falla, vuelve a intentar la carga normal.

Con `session.set_auto_prefetch(true)`, el propio ciclo de `update()` inicia la precarga mientras suena una pista y después de avanzar automáticamente. Se omite en reproducción aleatoria y en repetición de una sola pista. La opción está desactivada por defecto.

Con `session.playback_snapshot()` puedes leer la pista activa, el estado, la posición y la duración. Suscríbete con `session.subscribe_playback()` para recibir los cambios de los comandos y el progreso que se observa al llamar a `update()`. Si el receptor se retrasa y Tokio devuelve `Lagged`, crea una suscripción nueva y vuelve a leer `playback_snapshot()` para sincronizar la interfaz.

`session.subscribe_queue()` notifica altas, movimientos, eliminaciones y salidas de la cola para reproducir. Una entrada sale de la cola aunque su carga posterior falle. Si se repite la cola, la pista que vuelve al final conserva su identificador. Usa `pending_tracks()` para obtener la cola inicial o sincronizarla tras un aviso `Lagged`.

Activa la reproducción aleatoria con `session.set_shuffle(true)`. La pista en curso continúa y las siguientes se eligen al azar entre las pendientes de la ronda. Las pistas nuevas o enviadas al final por `RepeatMode::Queue` se incorporan a la siguiente ronda. `session.set_shuffle(false)` retoma el orden relativo de las pistas pendientes.

Programa el apagado con `session.set_sleep_timer(Duration::from_secs(900))?`. La cuenta atrás sigue durante las pausas. Al vencer, la siguiente llamada habitual a `update()` detiene la pista y conserva la cola. Usa `sleep_timer_remaining()` para mostrar el tiempo restante y `cancel_sleep_timer()` para cancelar el apagado. `stop()` también cancela el temporizador. Una duración cero detiene la reproducción de inmediato.

`session.set_playback_speed(1.25)?` ajusta la velocidad de la sesión entre `0.5×` y `2×`. El cambio usa la última posición conocida y conserva la pausa. La posición, la duración y los saltos siguen usando el tiempo del WAV original. Por defecto, el tono cambia junto con la velocidad.

`session.set_preserve_pitch(true)?` conserva el tono al cambiar el tempo de WAV mono o estéreo entre 8 y 48 kHz, mediante [WSOLA](https://docs.rs/wsola/0.3.0/wsola/). Este modo prepara las muestras de forma síncrona al iniciar, saltar dentro de una pista o cambiar la velocidad. Las pistas largas pueden tardar en prepararse. `set_preserve_pitch(false)` vuelve al modo que cambia el tono.

`session.set_normalization(true)?` activa la normalización por pista hacia **−14 LUFS**. El SDK mide el WAV completo de forma síncrona mediante [EBU R128](https://docs.rs/ebur128/0.1.11/ebur128/struct.EbuR128.html), limita el aumento a **12 dB** y la ganancia al pico de muestra de **−1 dBFS**. El volumen manual se aplica por separado. `track_loudness_lufs()` expone el valor integrado cuando la pista supera el umbral de medición. La normalización es opcional y admite WAV mono o estéreo entre 8 y 192 kHz.

El ecualizador ajusta graves, medios y agudos entre **−12 y +12 dB**. Los cambios se aplican durante la reproducción y siguen activos al cambiar de pista. El motor reserva margen de nivel cuando se realzan bandas. Usa `EqualizerSettings::default()` para volver a la respuesta plana.

```rust,ignore
use paint_core::session::EqualizerSettings;

session.set_equalizer(EqualizerSettings {
    bass_db: 3.0,
    mid_db: -2.0,
    treble_db: 1.0,
})?;
```

`session.preferences()` captura los ajustes de audio, repetición, modo aleatorio y precarga automática. La aplicación decide dónde guardar el JSON. Para restaurarlo, usa `session.apply_preferences(...)`. Los campos omitidos toman sus valores predeterminados. Los ajustes se aplican también sobre una sesión en curso y un error conserva las preferencias previas.

```rust,ignore
let json = serde_json::to_string(&session.preferences())?;
session.apply_preferences(serde_json::from_str(&json)?)?;
```

Para guardar en un archivo local con formato versionado, usa `session.preferences().save_to_file(path)?`. `PlaybackPreferences::load_from_file(path)?` recupera el archivo y devuelve `None` si aún no existe. También admite el JSON sin versión del ejemplo anterior. El guardado requiere que exista el directorio y conserva los archivos de versiones incompatibles.

```powershell
cargo test --locked --features local-playback --lib catalog_target_starts_from_the_resolved_timestamp
```

## Sesiones autorizadas

`SessionManager` empieza en modo anónimo. Una aplicación puede llamar a `activate(account_id, expires_at)` después de autorizar la cuenta mediante su propio proveedor. El SDK conserva en memoria el identificador de la cuenta y el vencimiento. `sign_out()` y cada nueva activación revocan las referencias de la activación anterior.

`sessions.subscribe()` devuelve un receptor asíncrono de cambios futuros. Los eventos distinguen activación, reactivación, cambio de cuenta, vencimiento y cierre. El SDK publica el vencimiento la primera vez que se comprueba la vigencia pasada la fecha límite. La aplicación puede programar esa comprobación con `lease.expires_at()`. Si el proveedor confirma que una sesión ya no es válida, `sessions.report_expired(&lease)` aplica el aviso solo a la activación que originó la consulta. Si un receptor se retrasa y pierde eventos, vuelve a consultar el estado actual.

Para preparar audio asociado a la cuenta, pasa `sessions.lease()?` a `AuthorizedPreparedPlayback::resolve`. El SDK comprueba la vigencia antes y después de llamar al proveedor. `session.play_authorized(&prepared, &sessions)?` exige la misma activación que preparó el audio. Al cerrar sesión, la aplicación puede llamar a `stop()` si también quiere detener el audio que ya estaba en curso.

La aplicación puede implementar `SessionStore` con un almacén que proteja la confidencialidad e integridad de las credenciales. `sessions.save(&mut store, credential)` guarda la sesión activa. `sessions.restore(&store, account_id)` comprueba la cuenta y el vencimiento y devuelve la credencial al consumidor. La aplicación sigue a cargo de verificar su vigencia con el proveedor remoto.

Para validar con el proveedor antes de activar la cuenta, usa `sessions.restore_verified(&store, account_id, verify).await`. El verificador recibe el registro y confirma la identidad y el vencimiento. El SDK aplica el menor de los vencimientos del registro y del proveedor. Un rechazo o la cancelación conserva la activación previa. Si el proveedor puede tardar indefinidamente, la aplicación puede cancelar la operación o aplicar un tiempo límite.

`sessions.forget(&mut store, account_id)` revoca esa cuenta si está activa y elimina su registro. Si el almacén falla, el cierre local se mantiene y la aplicación puede reintentar el borrado para la misma cuenta.

En Windows, `paint_core::auth::windows::WindowsStore::new("mi-aplicacion")?` crea el adaptador para el Administrador de credenciales. Usa un espacio de nombres estable y exclusivo de tu aplicación, e identificadores de cuenta opacos. Pasa una `WindowsCredential` a `sessions.save()`. El registro persiste para el mismo usuario de Windows en ese equipo y tiene un límite de 2560 bytes que incluye los metadatos. [Documentación de Windows](https://learn.microsoft.com/en-us/windows/win32/api/wincred/ns-wincred-credentialw)

```powershell
cargo test --locked --test auth_sessions
cargo test --locked --features local-playback --lib authorized_audio_rejects_expired_and_previous_account_sessions
```

La comprobación del almacén real usa dos credenciales sintéticas de nombre único. Inicia otro proceso para restaurarlas y las elimina al terminar.

```powershell
cargo test --locked --test windows_credentials windows_credential_round_trip -- --ignored --exact
```

## Cliente autenticado de YouTube Music

Después del login, la aplicación activa la cuenta con `SessionManager` y entrega los bytes de la cabecera `Cookie` de esa cuenta al cliente. Usa un `Client` configurado con `MUSIC_ORIGIN` y el contexto web vigente.

```rust,ignore
let ytm = client.authenticated(sessions.lease()?, &cookie, session_index, page_id)?;
let playlists = ytm.load_saved_playlists().await?;
let items = playlists.items(&sessions)?;
```

`ytm.home(None).await?` carga la portada autenticada completa. También acepta los parámetros de un chip, por ejemplo `ytm.home(Some(params)).await?`. El resultado `HomePage` contiene los chips y las secciones con filas tipadas como `SuggestionHit`; el cliente sigue las continuaciones antes de devolverlo.

`ytm.load_favorite_tracks().await?` y `ytm.load_playback_history().await?` conectan el cliente autenticado a las vistas de biblioteca existentes. Usa `tracks(&sessions)` o `entries(&sessions)` para leer la página actual, y `next_favorite_tracks(&page)` o `next_playback_history(&page)` para continuar.

Las mutaciones autenticadas también se pueden ejecutar sin implementar proveedores. `create_saved_playlist`, `rename_saved_playlist` y `delete_saved_playlist` actualizan la vista abierta de playlists. `append_playlist_track`, `remove_playlist_entry_from_view` y `move_playlist_entry_in_view` envían la edición a YouTube Music y marcan las páginas anteriores para refrescarse.

Para la cuenta predeterminada, usa `session_index = 0`. `page_id` es opcional y permite seleccionar un canal de marca. `account_menu()`, `browse()` y `continue_browse()` devuelven el JSON del servicio. `load_saved_playlists()` devuelve la vista paginada ya cargada con la activación del cliente. Un rechazo explícito de la sesión la marca como vencida.

El cliente aplica las cookies de YouTube Music recibidas en `Set-Cookie` antes de la siguiente petición. `ytm.cookie_header()?` devuelve la credencial actual para persistirla con `sessions.save(&mut store, cookie)?`. El cliente mantiene las rotaciones en memoria. La ventana de login y la obtención inicial de la credencial pertenecen a la aplicación que consume el SDK.

## Playlists guardadas

`SavedPlaylists::load(sessions.lease()?, proveedor).await` consulta la biblioteca mediante un proveedor autorizado que entrega resúmenes con título e ID de exploración. El SDK valida la sesión antes y después de la consulta. `playlists.items(&sessions)?` comprueba que la activación siga siendo la misma antes de exponer los resultados.

Para abrir una playlist guardada, llama a `playlists.load_tracks(browse_id, proveedor).await?`. El proveedor recibe la sesión, el ID y la continuación si corresponde. Lee las canciones con `pagina.tracks(&sessions)?` y solicita otra página con `pagina.next_page(proveedor).await?`. El SDK conserva la continuación en la página y devuelve `None` cuando la playlist se agota.

Para crear una playlist personal, usa `playlists.create(titulo, proveedor).await?`. La lista abierta incorpora la playlist cuando el proveedor confirma un título y un ID. El método devuelve el ID para abrirla con `load_tracks()`. Si el proveedor ya recibió una solicitud que se cancela o pierde la respuesta, consulta la lista antes de volver a crearla.

`playlists.rename(browse_id, nuevo_titulo, proveedor).await?` cambia el nombre de una playlist guardada. Cuando el proveedor confirma el mismo ID, la lista abierta muestra el título confirmado y conserva la posición de la playlist.

`pagina.append_track(video_id, proveedor).await?` añade una canción al final. El proveedor confirma el ID de la playlist y, si está disponible, entrega la primera página actualizada. Una edición confirmada invalida los cursores anteriores. Si el resultado es `RefreshRequired`, usa `pagina.refresh(proveedor_de_lectura).await?` para recuperar la primera página sin repetir la edición. Si el resultado del proveedor quedó incierto, consulta la playlist antes de volver a agregar la canción.

Para quitar una aparición concreta de una canción, abre la playlist con `playlists.load_entries(browse_id, proveedor).await?` y lee sus filas con `pagina.entries(&sessions)?`. Llama a `pagina.remove_entry(entry_id, proveedor).await?` con el ID de esa fila. El proveedor confirma el ID de la playlist y el de la aparición eliminada. El SDK invalida los cursores anteriores y aplica la página fresca cuando está disponible.

`pagina.move_entry(entry_id, Some(destino), proveedor).await?` mueve una aparición justo antes de otra entrada de la misma playlist. Pasa `None` para moverla al final. El SDK comprueba que la confirmación corresponda a la aparición y al destino solicitados. La vista aplica la página actualizada si está disponible e invalida las continuaciones anteriores.

`playlists.delete(browse_id, proveedor).await?` elimina la playlist completa cuando el proveedor confirma el mismo ID. El proveedor comprueba que la cuenta tenga permiso para borrarla. Las listas abiertas para esa activación ocultan la playlist y sus páginas anteriores quedan sin acceso a continuaciones ni ediciones. Si la respuesta se pierde, consulta el estado con el proveedor antes de reintentar.

`playlists.refresh(proveedor).await?` sincroniza la lista guardada. Tanto las páginas de canciones como las de entradas admiten `refresh()`. La sincronización conserva la vista previa si falla y descarta una respuesta si cambia la activación durante la consulta.

Las pruebas usan un proveedor simulado. La conexión en vivo con la biblioteca personal queda pendiente.

```powershell
cargo test --locked --test saved_playlists
```

## Canciones favoritas

`FavoriteTracks::load(sessions.lease()?, proveedor).await?` obtiene la primera página de favoritos. El proveedor recibe la activación y la continuación si corresponde. Lee las canciones con `pagina.tracks(&sessions)?` y pide otra página con `pagina.next_page(proveedor).await?`. La paginación conserva el cursor y descarta respuestas de sesiones vencidas o revocadas.

`set_favorite(&lease, &track, estado, proveedor).await?` solicita un estado explícito, `FavoriteStatus::Saved` o `FavoriteStatus::Removed`. Los cambios confirmados aparecen en las páginas ya abiertas. Una carga nueva toma como base la respuesta del proveedor. Solo hay una edición de favoritos pendiente por activación. Si se cancela una solicitud ya enviada, consulta de nuevo al proveedor para saber qué estado quedó guardado.

```powershell
cargo test --locked --test favorite_tracks
```

## Historial de reproducción

`PlaybackHistory::load(sessions.lease()?, proveedor).await?` obtiene la primera página de historial. El proveedor entrega las reproducciones de la más reciente a la más antigua. El SDK muestra una sola entrada por ID de canción y conserva la fecha de su última escucha cuando está disponible.

Con `local-playback`, `play_authorized()` actualiza el historial abierto al iniciar la pista. Puedes escuchar estos cambios con `historial.subscribe_updates(&sessions)?` y leer la vista actual con `historial.entries(&sessions)?`, sin otra consulta al proveedor. Los cambios quedan en memoria durante la activación. Para reproducciones de catálogo sin cuenta, `session.recent_history()` devuelve el historial local de esa sesión.

Pide otra página con `pagina.next_page(proveedor).await?`. El SDK elimina las repeticiones entre páginas. Una página puede quedar vacía si todas sus canciones aparecieron antes. `None` indica que se agotó el historial.

```powershell
cargo test --locked --test playback_history
```

## Funciones adicionales del SDK

- `MusicLink::parse` y `to_url` reconocen y generan enlaces directos de canciones y videos con marcas de tiempo, álbumes, artistas y playlists.
- `Client::public_feed` abre Inicio, Explorar, Novedades, Éxitos o Podcasts sin sesión. Usa `next_public_feed_page` para continuar. `moods_and_genres` lista categorías y `mood_or_genre` abre una de ellas.
- `SearchCategory::Podcasts` y `SearchCategory::Episodes` separan programas y episodios de la música. `podcast_show` abre un programa público, `next_podcast_episodes` continúa su lista y `podcast_episode` devuelve los detalles de un episodio.
- `CatalogRow::credits_browse_id` contiene el ID de créditos si aparece en el menú de la pista. Pásalo a `Client::song_credits` para consultar los nombres por función.
- `AuthenticatedClient::edit_playlist_metadata` actualiza descripción y privacidad. `set_artist_followed` y `set_collection_saved` modifican la biblioteca de la cuenta. `history_occurrences_page` devuelve cada escucha con un token opcional que la misma activación puede pasar a `remove_history_item`. Recarga la vista después de confirmar la eliminación.
- `enable_playlist_collaboration` obtiene un enlace de invitación, `join_collaborative_playlist` lo acepta y `disable_playlist_collaboration` cierra las contribuciones. Configura la privacidad de la lista antes de invitar colaboradores.
- Con `native-youtube`, `PlaybackService::set_volume` aplica un volumen lineal de 0 a 1. `export_pending_queue` devuelve un valor serializable y `replace_pending_queue` lo restaura. Se incluyen las pistas manuales pendientes ya cargadas, en su orden y con duplicados. La aplicación decide dónde persistir ese valor y la restauración genera IDs nuevos.

### Biblioteca y descubrimiento

- `library_collection` y `next_library_collection` leen las canciones guardadas, álbumes, artistas seguidos, podcasts o episodios de la cuenta mediante `LibraryCollectionKind`. Si hay opciones de orden en `LibraryCollectionPage::sort`, pasa una a `sort_library_collection`. Las canciones guardadas y `load_favorite_tracks` representan colecciones distintas. Usa las acciones de `LibrarySong` o de `album_song_library_actions` para añadir o quitar una canción. Los episodios guardados pueden incluir una acción para quitar su aparición exacta.
- `copy_playlist` crea una copia privada y `append_playlist` pasa el contenido de otra lista a una playlist existente. `set_playlist_voting` cambia quién puede votar. `search_history_suggestions` devuelve sugerencias del historial y permite eliminar cada una mediante `remove_search_history_suggestion`.
- `set_playlist_cover` carga bytes JPEG de hasta 5 MiB y aplica la portada después de que el servicio confirme la subida; `remove_playlist_cover` la quita de una playlist propia. `record_completed_playback` notifica una reproducción finalizada solo cuando la aplicación lo llama explícitamente.
- `charts_for_country("PE")` selecciona un ranking nacional y acepta `ZZ` para el global. `artist_catalog` conserva las secciones que devuelve YouTube Music y sus enlaces. Usa `artist_catalog_section` y `next_artist_catalog_section` para ampliar una sección.
- `track_related` sigue el enlace de recomendaciones que devuelve la pista. `taste_profile` obtiene los artistas sugeridos para la cuenta y `update_taste_profile` aplica una selección por índice.
- `album_details` incluye el ID de playlist que entrega el control de reproducción del álbum. Usa ese ID con `set_collection_saved` o `collection_radio`. `tuned_radio` configura la variedad, el descubrimiento y los filtros de una radio por canción. `personal_radio` ofrece la misma radio dentro de una sesión autenticada; `radio_next` y `next_personal_radio` conservan la configuración al paginar.

## Verificación

```powershell
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
## Reproducción sin conexión e importación M3U

Con la característica `native-youtube`, abre una sesión mediante
`PlaybackService::open_offline(Arc::new(store)).await?`, donde `store` es
un `OfflineMediaStore`. Usa `play_by_id` y `enqueue` con los identificadores
guardados. Esta sesión admite IDs propios de episodios y rechaza la radio y
las playlists remotas. Para reproducir una lista descargada, encola sus IDs
en orden. El reproductor carga cada archivo completo en memoria y usa el
decodificador existente para AAC/M4A y WAV.

Las descargas nuevas se verifican por tamaño y SHA-256. Las antiguas sin
huella se verifican por tamaño. Si falta el archivo o está dañado, vuelve a
solicitar la descarga con el mismo ID y una fuente vigente. La reproducción
offline nunca solicita una copia por red. Consulta `subscribe_events()` para
detectar fallos de lectura o decodificación.

Para importar, lee el archivo con `parse_m3u(&bytes)?`. Puedes previsualizar
las coincidencias con `source.resolve(&client).await?`. La operación
`authenticated.import_playlist(&source, title).await?` vuelve a resolver
las entradas y crea una playlist privada si hay coincidencias únicas.
Usa enlaces de YouTube Music o metadatos de `#EXTINF`. La búsqueda considera
la primera página y admite hasta tres segundos de diferencia de duración.
Revisa `matches` para identificar duplicados, ausencias y ambigüedades.
Si `failure` contiene un error, comprueba la playlist devuelta antes de
reintentar. `added` solo cuenta los lotes confirmados.

