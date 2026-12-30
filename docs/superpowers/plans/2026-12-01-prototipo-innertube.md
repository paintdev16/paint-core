# Plan de implementación del prototipo InnerTube

> Para ejecutar este plan, aplicar `executing-plans` o `subagent-driven-development`. Usar `test-driven-development` para cada tarea.

**Objetivo**. Construir una CLI en Rust que busque canciones de YouTube Music mediante el contrato observado en InnerTube, normalice los resultados y permita solicitar una segunda página.

**Arquitectura**. El paquete existente aloja la CLI y una biblioteca pequeña. La CLI llama al cliente, que prepara la solicitud y entrega el JSON al parser. Las pruebas usan un servidor local y respuestas sintéticas. La comprobación en vivo es explícita y depende del permiso aplicable de YouTube.

**Tecnologías**. Rust 2024, Tokio, reqwest con rustls, Serde y thiserror. Usar wiremock como dependencia de desarrollo si el grafo resuelto es compatible con el toolchain local.

**Especificación**. [prompt.txt](../../../prompt.txt), apartados de cliente, parser, búsqueda y pruebas, acotados por la decisión del chat de construir un prototipo de InnerTube sin YouTube Data API v3.

## Alcance

- Una operación de lectura anónima. Búsqueda de canciones y una continuación con el contexto de la misma sesión.
- YouTube Data API v3, claves de Google Cloud y OAuth quedan fuera del prototipo. Cuenta, biblioteca, mutaciones, streaming y DSP pertenecen a fases posteriores.
- Mantener `paint-core`, el paquete existente. El alcance del prototipo permite una biblioteca y un binario en el mismo paquete.
- Usar `ytm-rs` como referencia de comportamiento. Escribir código y fixtures originales. [Construcción de solicitudes](https://github.com/grapedjuice/ytm-rs/blob/2bd17a5dea4fcb611afb07d4ab36a363de181f63/src/ytmapi.rs#L422-L461) · [Búsqueda y paginación](https://github.com/grapedjuice/ytm-rs/blob/2bd17a5dea4fcb611afb07d4ab36a363de181f63/src/ytm.rs#L231-L243)
- Mantener configuración regional, versión del cliente y datos de visitante en una instancia del cliente. La CLI conserva el cursor en memoria durante la ejecución.
- Sin commits, push ni instalación de herramientas globales como parte del plan.

## Archivos

| Archivo | Responsabilidad |
|---|---|
| `Cargo.toml`, `Cargo.lock` | Dependencias y features efectivamente usadas. |
| `src/lib.rs` | Exportaciones de la biblioteca, modelos y errores tipados. |
| `src/parser.rs` | Decodificación de resultados iniciales y continuaciones. |
| `src/client.rs` | Solicitud de búsqueda, contexto del cliente y transporte HTTP. |
| `src/main.rs` | Argumentos, salida de consola y estados de error. |
| `tests/fixtures/*.json` | Respuestas sintéticas inicial, vacía, de continuación y de estructura desconocida. |
| `tests/search_http.rs`, `tests/search_cli.rs` | Contrato HTTP local y recorrido de la CLI. |
| `README.md` | Comandos, modo de prueba y restricciones de la prueba en vivo. |

## Casos para revisión

- Consulta vacía o compuesta por espacios · Error de entrada antes de enviar solicitudes.
- Página válida sin resultados o sin cursor · Salida normal y sin llamadas adicionales.
- Renderer desconocido entre filas válidas · Se conserva la fila válida. Una estructura de página desconocida genera un error de compatibilidad.
- HTTP 429 o tiempo agotado · Errores distinguibles, sin reintentos en esta primera versión.
- Cursor con caracteres reservados · Se conserva como valor JSON opaco y se envía con el mismo contexto.

## Tarea 1 · Modelos y parser

**Interfaz**. `Track { video_id: String, title: String, artists: Vec<String> }`, `SearchPage { tracks: Vec<Track>, continuation: Option<Continuation> }` y `Continuation` con su valor privado y redacción de `Debug`. El parser interno expone `parse_search_page(body: &[u8]) -> Result<SearchPage, Error>`.

- [x] Añadir fixtures originales y pruebas `parses_initial_page`, `parses_continuation_page`, `accepts_recognized_empty_page`, `ignores_unknown_row_in_recognized_page` y `rejects_unknown_page_shape`. Usar al menos una fila sintética con título `Canción de prueba`, artista `Artista de prueba` e ID `demoTrack01`. Comprobar que una página reconocida y vacía es distinta de un error de compatibilidad. Verificar que el JSON inválido produce un error de decodificación.
- [x] Ejecutar `cargo test --lib parser::tests` tras definir las firmas y confirmar que las pruebas fallan con el parser pendiente.
- [x] Implementar el parser para las formas inicial y de continuación observadas en la revisión fijada. Conservar el orden. Omitir filas ajenas a canciones en una página reconocida. Distinguir un campo opcional ausente de una envoltura de página desconocida.
- [x] Repetir las pruebas y verificar que pasan.

## Tarea 2 · Cliente HTTP y contrato

**Interfaz**. `ClientContext { client_version: String, language: String, region: String, visitor_data: Option<String> }`. `Client::new(config: ClientConfig) -> Result<Client, Error>`, `async fn search_songs(&self, query: &str) -> Result<SearchPage, Error>` y `async fn next_page(&self, cursor: &Continuation) -> Result<SearchPage, Error>`. La configuración incluye el destino, el contexto y el tiempo límite. El perfil observado de Music pertenece al adaptador.

- [x] Escribir pruebas de contrato en `tests/search_http.rs`. El servidor local debe comprobar el método, el destino, la consulta, el filtro de canciones y los campos relevantes del contexto. La continuación debe incluir el token sintético literal `test+/=token` y conservar los campos regionales y de sesión. Cubrir espacios en la consulta, HTTP 403, HTTP 429 y tiempo agotado. Confirmar que no se envían claves de API, tokens OAuth ni cookies de cuenta.
- [x] Ejecutar `cargo test --test search_http` con las firmas presentes y confirmar que las pruebas fallan por el transporte pendiente.
- [x] Implementar el cliente sobre la ruta de búsqueda observada, con un único cliente HTTP reutilizable por instancia y tiempo límite de 10 segundos por defecto. Desactivar redirecciones y reintentos automáticos. Aceptar HTTP solo para pruebas con destino loopback. Antes de decodificar, limitar el cuerpo a 4 MiB y aplicar el límite también si el servidor omite la longitud. Probar ese caso.
- [x] Repetir las pruebas. Verificar que superan tanto el recorrido de dos páginas como los casos de error. Los errores visibles distinguen entrada inválida, rechazo HTTP, cuota, timeout, JSON inválido y estructura incompatible.

## Tarea 3 · CLI y demostración

**Interfaz**. `cargo run -- search "consulta" [--next] [--language es] [--region PE]`. El destino local es explícito mediante `--base-url`. El destino fijo remoto se habilita con `--live`, mutuamente excluyente con `--base-url`. En modo en vivo la CLI siempre detecta la versión del cliente desde la página de Music.

- [x] Escribir `tests/search_cli.rs`. Verificar que una consulta con acentos conserva su texto, los resultados muestran título, artista e ID, y `--next` dispara como máximo una página adicional. Sin cursor debe terminar con éxito y una sola solicitud. La ausencia de un modo explícito debe mostrar ayuda y terminar sin acceso a la red.
- [x] Ejecutar `cargo test --test search_cli` y confirmar que el binario de partida no satisface el recorrido.
- [x] Implementar el flujo de la CLI y documentar los comandos en el README. Mostrar errores en stderr con código de salida distinto de cero. Excluir cursores, datos de visitante y cuerpos completos de las salidas de diagnóstico.
- [x] Ejecutar `cargo test --test search_cli` y demostrar dos páginas contra el servidor local.

## Verificación final

- [x] `cargo fmt --all -- --check`
- [x] `cargo check --locked --all-targets`
- [x] `cargo clippy --locked --all-targets -- -D warnings`
- [x] `cargo test --locked`
- [x] Los tests de la CLI prueban dos páginas y el caso sin cursor en Windows, sin credenciales ni llamadas externas.

## Validación en vivo

- [x] Probar en local la detección de la versión, la reutilización del contexto en ambas páginas y el fallo explícito cuando falta la versión.
- [ ] Confirmar permiso de YouTube para la prueba en vivo.
- [x] Verificar el recorrido con la salida de CLI compartida por el usuario el 1 de diciembre de 2026. La búsqueda `Pégate más` devolvió 20 resultados en la primera página y 19 en la segunda, con 39 IDs de video distintos. El comando usa los valores predeterminados de región e idioma (`PE` y `es`). La salida no incluye la versión detectada.

La deduplicación por ID tiene una prueba local que introduce un ID repetido en la segunda página y confirma que la CLI conserva una canción del mismo título con otro ID. La relevancia del orden y la separación de créditos de artistas dentro de una misma cadena quedan por evaluar con casos concretos. [Políticas de YouTube](https://developers.google.com/youtube/terms/developer-policies)
