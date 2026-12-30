# Diseño: podcasts, offline e integraciones del SDK

## Objetivo

Completar `paint-core` como SDK Rust para los flujos de podcasts, música
personal, escucha sin conexión, estadísticas y adaptadores externos enumerados
por el usuario, sin modificar la CLI.

## Enfoque

Se ampliarán los clientes y tipos Rust existentes con implementaciones locales
testeables y transportes/adaptadores explícitos. Para endpoints externos o
funciones variables se usarán credenciales y callbacks provistos por el
consumidor, nunca secretos integrados en el crate. El contenido descargado se
guardará mediante almacenamiento local configurable; la lógica de sincronizar
servicios de terceros será independiente de YouTube Music.

## Alcance

- Búsqueda y fichas tipadas de podcasts; suscripción, progreso y gestión de
  RSS con parser seguro y registro en cuenta cuando el servicio lo permita.
- Descarga persistente, catálogo de descargas, reproducción offline, listas
  automáticas e interfaces de importación de playlists.
- Historial/estadísticas locales y lectura de playlists oficiales de Recap.
- Adaptadores con configuración para Chromecast, AirPlay, controles multimedia,
  escucha compartida, Last.fm, ListenBrainz y Discord.
- Cobertura de pruebas unitarias y HTTP simuladas para cada flujo implementado.

## Límites

Los formatos y endpoints privados pueden cambiar sin aviso. El SDK no
prometerá acceso donde no haya contrato usable; las integraciones de terceros
requieren servicios, credenciales o soporte del sistema anfitrión. El proyecto
no implementará interfaz de usuario ni tocará la CLI.

## Fases

1. Modelos tipados de podcast, progreso reproducible, operaciones de cuenta y
   RSS con pruebas de parser, validación y transporte.
2. Almacenamiento de medios descargados, estado durable y reproducción offline
   reutilizando el motor local existente.
3. Estadísticas locales, importadores y lectura de Recap disponible.
4. Contratos/adaptadores externos y controles multimedia por plataforma;
   pruebas con implementaciones simuladas.

El usuario autorizó implementar todo lo anterior, así que este documento
registra la interpretación de la solicitud y no bloquea el inicio.
