# Ampliación de paint-core por fases

El SDK de Rust conserva sus interfaces existentes y amplía sus tipos públicos. Las
fases usan pruebas locales con respuestas controladas y verifican también la
suite existente. La CLI queda fuera del alcance.

1. Enlaces públicos y edición de metadatos de playlists. Añadir las pruebas
   de ida y vuelta de enlaces, el rechazo de entradas inválidas y las pruebas
   HTTP de descripción y privacidad.
2. Catálogo, descubrimiento y biblioteca. Extender los modelos y la
   paginación para Explorar, fichas, podcasts, créditos, perfil de gustos,
   biblioteca, historial y colaboración. Verificar las lecturas y escrituras
   autenticadas con sesiones vigentes y revocadas.
3. Motor de reproducción. Exponer controles en PlaybackService y añadir
   persistencia de cola, selección de calidad y salida, transiciones y video
   con pruebas de estado y salida sintética.
4. Almacenamiento e integraciones. Implementar podcasts RSS, descargas,
   subida de música, importación, estadísticas, salidas remotas, escucha
   compartida y adaptadores con pruebas de persistencia y recuperación.
5. Funciones oficiales de acceso variable. Verificar Recap, Samples, Match
   musical, Ask Music y RSS de cuenta antes de ofrecer métodos específicos.

## Entregas realizadas

- Fase 1. `MusicLink` y edición de privacidad y descripción confirmada
  por el servidor. Pruebas de enlaces y mutaciones de playlist.
- Fase 2. Inicio y Explorar públicos, categorías, créditos mediante el
  identificador del catálogo, búsqueda y fichas de podcasts. Acciones de
  biblioteca, invitaciones de colaboración e historial con tokens de
  eliminación que pertenecen a la activación que consultó el historial.
  Pruebas HTTP locales.
- Fase 3. Control de volumen y exportación y restauración de pistas manuales
  pendientes en `PlaybackService`. Pruebas de ganancia, duplicados, orden,
  metadatos y rechazo de restauraciones inválidas.

Las fases 2 y 3 siguen abiertas para las funciones pendientes enumeradas
arriba. Las fases 4 y 5 requieren sus correspondientes implementaciones y
pruebas.

## Continuación de la fase 2

- [x] Biblioteca. Lecturas tipadas de canciones, álbumes, artistas y podcasts
  guardados. Validar paginación, aislamiento entre cuentas y acciones de
  biblioteca con respuestas HTTP locales. Incluye orden, acciones de pistas,
  guardado de episodios y portadas personalizadas de playlists.
- [x] Playlists e historial. Copia, votación e historial de búsqueda para las
  operaciones con contrato comprobado. Verificar respuestas, tokens y
  errores sin usar cuentas reales. Incluye añadir pistas a playlists y
  notificación explícita de una reproducción completada.
- [x] Descubrimiento. Rankings por país, secciones de artista y perfil de gustos.
  Verificar los parámetros de navegación y su presentación en tipos del SDK.
- [x] Radio y recomendaciones. Conservar la continuidad de la emisora al paginar
  y usar destinos de navegación emitidos por el catálogo donde corresponda.
  Incluye una radio autenticada y recomendaciones relacionadas con una pista.

Esta continuación se verificó con respuestas HTTP locales. Quedan fuera los
flujos que no tienen un contrato estable o requieren una fase independiente,
como borrar todo el historial de cuenta, subir una colección personal de
música y las funciones experimentales de Samples, Ask Music y Recap.

## Trabajo restante: podcasts, offline e integraciones

Diseño: `docs/superpowers/specs/2026-12-06-rss-offline-integrations-design.md`.

1. [x] Completar las operaciones tipadas de podcast existentes con suscripción,
   progreso remoto, progreso local y descarga/parseo de RSS. La búsqueda de
   episodios y programas está expuesta por `search_catalog`.
2. [x] Reproducción local con `PlaybackService::open_offline`, comprobación
   de integridad y recuperación al solicitar de nuevo la descarga.
3. [x] Resolución de entradas M3U por enlace o metadatos y creación de una
   playlist privada por lotes con informe de coincidencias y errores.
4. [~] Añadir estadísticas locales persistentes para generar resúmenes propios.
   Leer playlists oficiales de Recap desde enlaces que provea el consumidor
   sigue disponible mediante playlist pública; no hay endpoint oficial estable
   para descubrirlas automáticamente.
5. [ ] Definir adaptadores configurables para Cast, AirPlay, controles
   multimedia, escucha compartida, Last.fm, ListenBrainz y Discord; probar
   contratos con fakes e implementar transportes solo donde exista protocolo
   documentado y usable sin claves distribuidas por el crate.
6. [x] Verificar el SDK con pruebas all-features y formato; Clippy debe quedar
   limpio antes de completar esta entrega.
7. [ ] Verificar que los cambios no incluyan archivos de CLI.
