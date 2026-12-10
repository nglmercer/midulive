# Plan de implementación: TikTok con Streamlabs en Midulive

> **Documento para agentes LLM.** Contiene todo el contexto, las decisiones de
> arquitectura ya tomadas y las tareas ordenadas para implementar la emisión a
> TikTok con credenciales automáticas vía Streamlabs, reemplazando la entrada
> manual de servidor/clave como camino principal (el modo manual queda como
> fallback). No improvises decisiones marcadas como DECIDIDO; si un hecho del
> código contradice el plan, para y repórtalo en vez de adivinar.

---

## 0. Contexto esencial (léelo antes de tocar nada)

### 0.1 Qué es Midulive

App de escritorio de streaming (macOS y Linux) escrita en Rust con GPUI.
Retransmite por RTMP/RTMPS a múltiples destinos (Twitch, YouTube, Kick,
TikTok, X, Custom). Hoy, TikTok es un destino RTMP manual: el usuario copia
servidor y clave desde TikTok LIVE Studio / LIVE Producer.

Convenciones del repo (obligatorias):

- Comentarios y documentación del código **en español**; identificadores en inglés.
- Toda cadena visible en UI va con `tr("español", "english")` o `trf!()` (ver `src/i18n.rs`).
- Tests: `forge test` (incluye tests de UI en ventana headless). **Los tests no
  tocan la red** salvo los marcados `#[ignore]`.
- El crate principal prohíbe `unsafe` (`#![forbid(unsafe_code)]` en `src/main.rs`).
- HTTP bloqueante en hilos dedicados; **no** hay `tokio` ni `reqwest` y no se
  añadirán. La pila TLS es rustls compartida con RTMPS.
- `config.json` se guarda atómicamente con permisos `0600` y ya contiene
  secretos (claves de emisión, tokens de Twitch/YouTube).
- GPUI: entidades `Entity<T>`, patrones `cx.spawn`, `cx.new`, `WeakEntity`,
  `settings_changed(cx)` para persistir. Estudia `src/ui/twitch.rs` y
  `src/ui/youtube.rs` antes de escribir UI.

### 0.2 Estado git y apilado de branches

**IMPORTANTE**: en el momento de escribir este plan el repo está en medio de un
rebase (`feature/noise-filter` sobre `devin/1796891266-linux-port-base`) con un
conflicto en `src/ui/settings.rs`. La cadena de trabajo actual es:

```
upstream/main (midudev)
  └─ devin/1796891266-linux-port-base   (port Linux + mejoras)
       └─ feature/noise-filter           (rebasing…)
```

Instrucciones de branching:

1. **No empieces hasta que el rebase de `feature/noise-filter` esté terminado.**
   Verifica con `git status` que no hay rebase en curso.
2. Crea la branch de trabajo apilada en la punta de esa cadena:

   ```bash
   git checkout feature/noise-filter        # o la punta integrada vigente
   git checkout -b feature/tiktok-streamlabs
   ```

3. Un commit por fase (ver §4). Mensajes en el estilo del repo
   (`feat:`, `fix:`, `refactor:`, `test:`, en inglés, imperativo, minúsculas).
4. No uses force-push ni reescribas branches ajenas. No toques `main`.

### 0.3 Por qué Streamlabs y por qué este diseño

- TikTok **no** ofrece API pública para crear salas RTMP de creadores
  ordinarios. Streamlabs sí tiene una integración (privada/no documentada) que
  usan tanto `keygenerator_tiktok` como el plugin `obs-multi-rtmp` y el propio
  Streamlabs Desktop. StreamElements no tiene nada público equivalente.
- La API es **interna y no documentada**: puede romperse. El modo manual queda
  siempre como fallback. Esto es un requisito de diseño, no una opción.
- Midulive no tiene WebView interactiva (sus fuentes de navegador son snapshots
  offscreen). El login será **navegador del sistema + loopback PKCE**, igual
  que el login de YouTube ya existente y igual que el modo "external auth" del
  propio Streamlabs Desktop.

### 0.4 Material de referencia (no copies código; extrae protocolo y diseño)

| Fuente | Ruta/URL | Para qué |
|---|---|---|
| keygenerator_tiktok | `/tmp/keygenerator-tiktok-review` | Contrato de API, constantes, edge cases probados en vivo. Licencia: all rights reserved — **no copiar código** |
| obs-multi-rtmp (rama) | `/tmp/obs-multi-rtmp-review` | Ciclo de vida exactly-once, ledger, 401/403. C++/Qt — no portable |
| obs-multi-rtmp master | `github.com/nglmercer/obs-multi-rtmp/blob/master/src/platform/tiktok-session.cpp` | Máquina de estados endpoint/local separada (diseño) |
| Streamlabs Desktop | `github.com/streamlabs/desktop/blob/master/app/services/platforms/tiktok.ts` y `.../tiktok/api.ts` | **Referencia autoritativa**: scopes, start/end, auth externa en `app/services/user/auth-module.ts` |

Si `/tmp/keygenerator-tiktok-review` o `/tmp/obs-multi-rtmp-review` no existen
en tu entorno, no pasa nada: este documento contiene todo lo necesario.

---

## 1. Especificación del protocolo (fuente de verdad)

### 1.1 Login: PKCE + loopback

```
verifier  = hex(random_bytes(64))       // 128 caracteres hex minúsculas
challenge = base64url_sin_padding(sha256(verifier_ascii))
listener  = TcpListener en 127.0.0.1:0  // puerto aleatorio del SO
```

URL de login (abrir con `cx.open_url`):

```
https://streamlabs.com/slobs/login
  ?_=<timestamp_ms>
  &skip_splash=true
  &external=electron
  &tiktok
  &force_verify
  &origin=slobs
  &port=<puerto>
  &code_challenge=<challenge>
  &code_flow=true
```

(OJO: usa `/slobs/login`, **no** `/m/login` — esa variante es para WebViews
embebidas. `tiktok` y `force_verify` van como flags sin valor, tal cual.)

Callback al loopback: query con `success=true&code=<code>` o
`success=false&reason=<reason>`. Cualquier otra petición (favicon, etc.) se
responde 200 genérico y se ignora. Sirve una página HTML localizada de
éxito/error y cierra la pestaña conceptualmente ("ya puedes volver a Midulive").

Canje (desde Midulive, HTTPS directo, **sin seguir redirects**):

```
GET https://streamlabs.com/api/v5/slobs/auth/data?code_verifier=<verifier>&code=<code>
```

Respuesta:

```json
{ "success": true,
  "data": { "oauth_token": "...", "platform": "tiktok", "platform_id": "...",
            "platform_token": "...", "platform_username": "...", "token": "..." } }
```

De todo esto solo se necesita `oauth_token` (es el **token de API de
Streamlabs**, no un token de TikTok) más el username para mostrar. El código es
de un solo uso: **nunca reintentar el mismo canje**; si hay timeout, el login
falla y el usuario reintenta desde cero.

No hay `state` OAuth ni `client_id` ni `redirect_uri` registrada: es un flujo
interno de Streamlabs. No inventes parámetros extra.

### 1.2 API TikTok vía Streamlabs

Base: `https://streamlabs.com/api/v5/slobs/tiktok`

Cabeceras en **todas** las llamadas:

```
Authorization: Bearer <oauth_token>
User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) StreamlabsDesktop/1.17.0 Chrome/122.0.6261.156 Electron/29.3.1 Safari/537.36
Accept: application/json
```

El User-Agent es un requisito de compatibilidad. Centralízalo en una constante
`STREAMLABS_USER_AGENT` y **no lo "modernices"**. Comentario obligatorio en el
código explicando que es paridad intencionada con Streamlabs Desktop.

Endpoints:

| Método | Ruta | Uso |
|---|---|---|
| GET | `/info` | perfil + elegibilidad live (`reason`, `can_be_live`, `application_status`, `user`, `audience_controls_info`) |
| GET | `/info?category=<query>` | búsqueda de categorías; query truncada a **25 chars Unicode** o el servidor puede devolver 500 |
| POST | `/stream/start` | multipart: `title`, `device_platform`, `category`, `audience_type` → `{id, rtmp, key, chat_url?}` |
| POST | `/stream/<id>/end` | terminar la sala. 404 / already-ended = éxito idempotente |

`device_platform`: `darwin` en macOS, `linux` en Linux (los valores crudos de
`process.platform` de Node; en Rust: `cfg!(target_os = "macos")` → `darwin`,
si no → `linux`; no hay build Windows por ahora pero escribe el caso `win32`).

`category`: el `game_mask_id` de la categoría elegida; **cadena vacía =
"Other"** (así lo hace Streamlabs Desktop: su pseudo-categoría `tiktok-other`
se envía como `""`).

`audience_type`: `"0"` todos, `"1"` contenido maduro. Enviar siempre (default `"0"`).

Las categorías devueltas son `{full_name, game_mask_id}`; **no** existe un
campo `id` fiable en vivo. NO uses `/stream/current` (responde 405).

`/api/v5/slobs/tiktok/refresh` existe pero refresca el token de plataforma
TikTok para las APIs directas de TikTok (chat/viewer count) — **fuera de
alcance**. Las llamadas start/end/info usan el `oauth_token` de Streamlabs y no
tienen refresh: un 401 significa sesión inválida → reconectar.

### 1.3 Elegibilidad (live access)

Autenticación ≠ permiso para emitir. Modelo de `reason` (numérico) según
Streamlabs Desktop:

| `reason` | significado | comportamiento en Midulive |
|---|---|---|
| `1` (APPROVED) | integración nativa aprobada | modo automático disponible |
| `2` (APPROVED_OBS, "legacy") | acceso RTMP manual clásico | modo automático NO; ofrecer modo manual + link a livecenter |
| `0` (NOT_APPROVED) | denegado/no aprobado | bloquear start, mostrar aplicación |
| `-1` (RELOG) | scopes desactualizados | pedir re-vincular la cuenta |

`application_status.status`: `approved` / `rejected` / `never_applied` —
úsalo solo para el texto de la UI. `can_be_live` es booleano opcional: si es
explícitamente `false`, bloquea el start; si falta o es null, **fail open** (el
servidor es el árbitro final). Un `/stream/start` exitoso confirma elegibilidad
sin más probes.

URL de solicitud de acceso (el `id` es la integración pública de Streamlabs,
no un secreto):

```
https://www.tiktok.com/falcon/live_g/live_access_pc_apply/intro/index.html?id=GL6399433079641606942&lang=<locale>
```

URLs útiles: live monitor `https://livecenter.tiktok.com/live_monitor?lang=<locale>`,
producer (legacy) `https://livecenter.tiktok.com/producer?lang=<locale>`.

Errores de la API: cuerpo JSON con `data.code` tipo `access_token_invalid`,
`scope_not_authorized`, `user_already_live`, `rate_limit_exceeded`. Mapea:

- HTTP 401 o `access_token_invalid` → sesión inválida: marcar `expired`, pedir reconectar. **No borrar el token automáticamente**.
- HTTP 403 / scope errors → cuenta válida sin permiso LIVE: mantener sesión, mostrar gate.
- `user_already_live` → error accionable: "ya estás en directo en otro
  dispositivo; termina ese directo desde el Live Center" + abrir live monitor.

---

## 2. Decisiones de arquitectura (DECIDIDO — no reabrir)

1. **D1. Sin WebView**: navegador del sistema + loopback, replicando el patrón
   de `src/youtube/api.rs` (`Authorization` con `TcpListener::bind(("127.0.0.1", 0))`,
   deadline ~10 min, cancel con `AtomicBool`, página HTML local).
2. **D2. Sin tokio/reqwest**: se extiende `src/twitch/http.rs` (rustls
   bloqueante). Las llamadas se ejecutan con el helper `blocking()` que ya
   existe en `src/ui/twitch.rs` (spawnea un hilo y espera por canal async).
3. **D3. Credenciales efímeras en memoria**: `rtmp`/`key` devueltos por
   `/stream/start` NUNCA se escriben en `config.json`. Al arrancar la emisión
   se clona la config y se inyectan en el clon que recibe el engine. Los campos
   manuales del destino quedan intactos como fallback.
4. **D4. Token en `config.json`**: `oauth_token` se guarda en
   `config.tiktok` (ya es `0600`). `Debug` redactado manualmente. El acceso se
   encapsula para poder migrar a keyring en el futuro, pero keyring NO es parte
   de esta feature.
5. **D5. Modo Manual/Streamlabs explícito**: `TikTokSettings.mode`, default
   `Manual` (migración no destructiva: los usuarios actuales no notan nada).
6. **D6. Endpoint remoto separado del output local**: máquina de estados
   propia (`TikTokLiveSession`) con contador de generación; el engine no se
   entera de nada — recibe una config clonada ya inyectada.
7. **D7. Exactly-once end con ledger persistente**: todo `stream_id` creado se
   registra en `config.tiktok_pending_end` ANTES de arrancar RTMP y solo se
   borra cuando `/stream/<id>/end` confirma (o 404). Al arrancar la app se
   reintenta el cierre de los pendientes.
8. **D8. Sin reintentos a ciegas tras fallo incierto de creación**: si
   `/stream/start` falla por red/timeout/5xx/respuesta inválida, el LIVE pudo
   crearse sin que conozcamos su id y no hay endpoint para consultarlo
   (`/stream/current` = 405). Se marca `CreationUncertain`, se muestra al
   usuario ("comprueba el Live Center") y no se reintenta automáticamente; el
   usuario puede reintentar manualmente pasados unos segundos.
9. **D9. Categoría por selección explícita**: búsqueda con picker, nunca
   fuzzy-match silencioso. Opción "Other" explícita que envía `""`.
10. **D10. Scope mapping como §1.3**: `reason` es la fuente primaria;
    `can_be_live` solo bloquea cuando es `false` explícito.
11. **D11. Sin imports de Streamlabs Desktop**: no leer tokens/cookies de la
    instalación local de Streamlabs. Login explícito siempre.
12. **D12. i18n y convenciones**: comentarios en español, `tr()`/`trf!()` en
    toda la UI, estilo visual copiado de los bloques de Twitch/YouTube.

---

## 3. Diseño detallado

### 3.1 Módulos nuevos

```
src/tiktok/
  mod.rs        // re-exports, constantes (UA, URLs, límites)
  auth.rs       // loopback + PKCE + exchange (bloqueante)
  api.rs        // cliente Streamlabs/TikTok (bloqueante) + parsers puros
  models.rs     // tipos serde tolerantes + redacción de secretos
  lifecycle.rs  // TikTokLiveSession: máquina de estados del endpoint remoto
src/ui/tiktok.rs  // entidad TikTok (login, validación, elegibilidad) + settings_block
```

`src/main.rs`: añadir `mod tiktok;` junto a `mod twitch; mod youtube;`.

### 3.2 `src/tiktok/models.rs`

```rust
/// Token de API de Streamlabs. `Debug` redactado SIEMPRE.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamlabsToken(pub String);
impl fmt::Debug for StreamlabsToken { /* "<redacted len=N>" */ }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveAccess {
    Approved,      // reason = 1 → automático disponible
    LegacyManual,  // reason = 2 → solo RTMP manual
    NotApproved,   // reason = 0
    Relog,         // reason = -1
    Unknown,       // falta el campo / probe falló → fail open
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct InfoResponse {
    pub reason: Option<i32>,
    pub can_be_live: Option<bool>,
    pub user: Option<UserInfo>,          // username, display_name, avatar_url, open_id
    pub application_status: Option<ApplicationStatus>,  // status, timestamp
    pub audience_controls_info: Option<AudienceControls>,
    pub categories: Vec<CategoryEntry>,  // solo presente en búsquedas
}

#[derive(Debug, Clone, Deserialize)]
pub struct CategoryEntry { pub full_name: String, pub game_mask_id: String }

#[derive(Debug, Clone)]
pub struct StartedStream { pub id: String, pub rtmp: String, pub key: StreamKey, pub chat_url: Option<String> }
// StreamKey: wrapper con Debug redactado, igual que StreamlabsToken.
```

Errores (en `api.rs` o `models.rs`):

```rust
pub enum TikTokError {
    Network(String), Timeout(String),
    Auth,                    // 401 / access_token_invalid
    Forbidden,               // 403 / scope errors
    AlreadyLive,             // data.code == user_already_live
    RateLimited,
    Server(u16),
    InvalidResponse(String),
}
impl TikTokError { pub fn is_creation_uncertain(&self) -> bool /* Network|Timeout|Server|InvalidResponse */ }
```

Parseo de errores: intenta `data.code`/`data.message`, luego `message` de
primer nivel, luego cuerpo truncado a 200 chars — **nunca** incluyas tokens en
mensajes de error.

### 3.3 `src/tiktok/api.rs` (bloqueante, sobre `crate::twitch::http`)

```rust
pub struct Client { token: StreamlabsToken }

impl Client {
    pub fn new(token: StreamlabsToken) -> Self;
    pub fn info(&self) -> Result<InfoResponse, TikTokError>;
    pub fn search_categories(&self, query: &str) -> Result<Vec<CategoryEntry>, TikTokError>;
    // trim + truncate a 25 chars Unicode con .chars().take(25); vacía = sin query inicial
    pub fn start_stream(&self, title: &str, category_id: &str, audience_type: &str) -> Result<StartedStream, TikTokError>;
    pub fn end_stream(&self, id: &str) -> Result<(), TikTokError>;  // 404 = Ok
}
```

Funciones puras testeables sin red:

- `pub(crate) fn auth_url(port: u16, challenge: &str, timestamp_ms: u64) -> String`
- `pub(crate) fn exchange_url(code: &str, verifier: &str) -> String`  (¡nunca loguear!)
- `pub(crate) fn multipart_body(fields: &[(&str,&str)], boundary: &str) -> Vec<u8>`
- `pub(crate) fn parse_start_response(status: u16, body: &[u8]) -> Result<StartedStream, TikTokError>`
- `pub(crate) fn parse_info(bytes) / parse_categories / parse_error`
- `pub(crate) fn truncate_chars(s: &str, n: usize) -> &str`  (chars, no bytes)

Todos los endpoints hardcodeados a `https://streamlabs.com` — inyecta el host
como constante con `#[cfg(test)]` si hiciera falta, pero los tests deben ser de
funciones puras, sin red.

### 3.4 `src/tiktok/auth.rs`

Replica la estructura de `src/youtube/api.rs::Authorization` (léelo primero),
con estas diferencias:

- `Pkce` propio de Streamlabs: verifier = **64 bytes aleatorios en hex** (128
  chars). Puedes reutilizar `sha256`/`base64url` de `crate::youtube::pkce`,
  pero NO el `Pkce` de YouTube (ese usa 32 bytes base64url).
- Sin `state` ni `client_id`.
- `finish()` no hace POST de token: hace GET a `exchange_url` con
  `http::request` usando `Options { follow_redirects: false, user_agent: STREAMLABS_UA }`.
- Validación de callback: parsea query de la primera línea HTTP; acepta
  `success=true&code=...`; `success=false&reason=...` → error localizado.
- Deadline 10 minutos, cancelación con `AtomicBool`, una sola aceptación.

```rust
pub struct Authorization { listener, verifier: String, pub url: String }
impl Authorization {
    pub fn start() -> Result<Self>;   // construye listener + url con auth_url()
    pub fn finish(self, cancel: &AtomicBool) -> Result<StreamlabsToken, ...>; // espera + canje
}
```

### 3.5 HTTP: ampliar `src/twitch/http.rs`

Hoy `request()` fija `User-Agent: Midulive/<version>` y sigue redirects GET
(máx 5). Cambios mínimos y retrocompatibles:

```rust
pub struct Options<'a> {
    pub user_agent: Option<&'a str>,   // default: Midulive/<ver>
    pub follow_redirects: bool,        // default: true (comportamiento actual)
}
pub fn request_opt(method, url, headers, body, opts: &Options) -> Result<Response>;
// request() existente delega en request_opt con defaults → cero impacto en Twitch/YouTube
```

Añade variante de cuerpo:

```rust
pub enum Body<'a> { None, Form(String), Json(&'a serde_json::Value), Multipart { boundary: String, data: Vec<u8> } }
// Content-Type: multipart/form-data; boundary=<boundary>
```

Tests unitarios: serialización multipart exacta (CRLFs, `--boundary--` final,
`Content-Disposition: form-data; name="x"`), y que `request()` sigue
compilando igual en los usos existentes.

### 3.6 Config (`src/config.rs`)

```rust
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TikTokSettings {
    pub mode: TikTokMode,            // default Manual
    pub title: String,               // vacío → fallback "TikTok Live" al crear
    pub category_id: String,         // game_mask_id; "" = Other explícito o sin elegir
    pub category_name: String,       // para mostrar sin re-buscar
    pub audience_type: String,       // "0" | "1", default "0"
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum TikTokMode { #[default] Manual, Streamlabs }
// serde: que deserialice tanto snake_case como los valores nuevos; añade test.

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TikTokAccount {
    pub username: String,
    pub display_name: String,
    pub open_id: String,
    pub oauth_token: StreamlabsToken-like String,   // redactar en Debug manual
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TikTokPendingEnd { pub stream_id: String }
```

En `Config` (que ya tiene `#[serde(default)]` global):

```rust
pub tiktok: Option<TikTokAccount>,
pub tiktok_settings: TikTokSettings,
pub tiktok_pending_end: Vec<TikTokPendingEnd>,
```

Tests de migración: un JSON de config actual (sin campos tiktok) deserializa
con `mode == Manual` y todo vacío; roundtrip de ser/de.

Helper en `Config` o `MainView` (no en `Destination`, que no conoce la config):

```rust
/// true si el destino puede emitir: manual configurado, o TikTok en modo
/// Streamlabs con cuenta vinculada.
pub fn destination_ready(&self, dest: &Destination) -> bool;
```

y úsalo en: `set_destination_enabled` (gate), `preflight_problems` (firma
necesitará acceso a config entera — ya la recibe), el panel de destinos y la
tarjeta de ajustes, en todos los lugares que hoy llaman `dest.is_configured()`
(sección §4 fase 6 lista los sitios exactos).

### 3.7 `src/tiktok/lifecycle.rs` — la pieza crítica

```rust
pub enum LiveState {
    Idle,
    Creating { generation: u64 },
    Ready,           // hay endpoint vivo
    Ending,
    Error(String),
    CreationUncertain,   // ver D8
}

pub struct TikTokLiveSession {
    state: LiveState,
    generation: u64,
    stream_id: Option<String>,
    endpoint: Option<(String /*rtmp*/, StreamKey)>,
    client: Option<Client>,
}
```

API (todo pensado para ser llamado desde `MainView` vía el helper `blocking`):

```rust
impl TikTokLiveSession {
    /// POST /stream/start en hilo. Devuelve (rtmp, key) listos para inyectar.
    /// Registra stream_id en el ledger persistente ANTES de devolver éxito.
    pub fn create(&mut self, ...) -> Result<(String, StreamKey), TikTokError>;
    /// POST /stream/<id>/end best-effort en segundo plano. 404 = éxito.
    /// Solo borra el ledger cuando el servidor confirma.
    pub fn end(&mut self, ...);
    pub fn cancel_pending(&mut self);   // ++generation; si la creación termina tarde → cleanup inmediato
    pub fn endpoint(&self) -> Option<...>;
}
```

Reglas de oro (testéalas):

1. Creación exitosa pero cancelada/obsoleta mientras volvía la respuesta →
   llamar a `end` de inmediato (huérfano adoptado-tarde).
2. `end` exactamente una vez por id (ledger en memoria + persistente).
3. Si `end` falla por red: conservar `stream_id` en ledger y estado `Ready`
   (reintento al próximo arranque o acción manual).
4. `CreationUncertain` bloquea nuevos `create()` hasta que el usuario lo
   resuelve explícitamente (botón "Reintentar"/"Descartar" o nueva validación).
5. Nada de esto bloquea el hilo de UI.

### 3.8 Integración con el arranque/parada (`src/ui/main_view.rs`)

Flujo actual: `toggle_stream` → preflight → `start_stream` →
`engine.start_stream(&self.config)` (síncrono). Nuevo flujo:

```
toggle_stream (start):
  ¿hay destino TikTok enabled en modo Streamlabs con cuenta?
    sí → estado "preparando" en UI; spawn:
         tiktok.create(title, category, audience)
         éxito → let mut cfg = self.config.clone();
                 inyectar server/key en el destino TikTok del clon
                 engine.start_stream(&cfg)
                 si engine falla → tiktok.end() inmediato + notificación
         fallo → notificación localizada; NO arrancar (o arrancar sin TikTok
                 solo si el usuario elige "Emitir igualmente" — ver nota)
    no → camino actual
```

Nota de UX: si la creación de TikTok falla pero hay otros destinos, ofrece el
mismo diálogo de preflight "Emitir igualmente / Cancelar" en vez de bloquear
toda la emisión. Implementa lo más simple: la creación de TikTok se trata como
un problema de preflight más cuando falla de forma inequívoca.

Parada:

- `toggle_stream` cuando ya emite: hoy llama `engine.stop_stream()` directo.
  Después de eso, `tiktok.end_active()` (best-effort, background).
- `set_destination_enabled(id, false)` en caliente para el destino TikTok →
  `end` tras quitar el destino del engine.
- `set_destination_enabled(id, true)` en caliente en modo Streamlabs → crear el
  endpoint ANTES de `engine.add_destination` con el clon inyectado; si add
  falla, end inmediato.
- `Shell::shutdown` (líneas ~1719-1732 de main_view.rs): disparar
  `tiktok.end_active()` junto a `engine.shutdown()`, sin bloquear la salida más
  que un timeout corto (2-3 s); el ledger persistente cubre el resto.
- Al arrancar la app: tras validar la cuenta, procesar
  `config.tiktok_pending_end` en background (borrar cada id solo tras end
  confirmado).

`MainView` crea la entidad en `new` igual que Twitch/YouTube
(líneas ~292-295) y la arranca en `MainView::start` (~línea 1623) con
`config.tiktok.clone()`.

### 3.9 `src/ui/tiktok.rs` — entidad y ajustes

Entidad `TikTok` siguiendo el patrón de `YouTube`:

```rust
pub enum Login { Idle, Waiting { url: String }, Finishing, Failed(String) }
pub enum AccessState { Unknown, Checking, Ready(LiveAccess), Denied {...}, Relog, Error }

pub struct TikTok {
    main: WeakEntity<MainView>,
    window: Option<AnyWindowHandle>,
    pub account: Option<TikTokAccount>,   // copia de config
    pub login: Login,
    login_attempt: u64,
    cancel: Option<Arc<AtomicBool>>,
    pub expired: bool,
    pub access: AccessState,
    pub live: TikTokLiveSession,          // o en MainView; decide y documenta
}
```

Métodos: `start(account, window, cx)` (restaura y valida con `/info` en
background), `begin_login`, `cancel_login`, `finish_login` (valida `/info`
ANTES de persistir la cuenta — si la validación falla no se guarda nada),
`logout` (sin revocación: no hay endpoint; borrar local), `refresh_access`.

`settings_block(tiktok, main, cx) -> AnyElement` copiando el estilo de
`super::twitch::settings_block` / `super::youtube::settings_block`:

- Sin cuenta: botón primario **"Conectar con TikTok"** + texto explicativo
  ("La autorización se hace en la web de Streamlabs/TikTok; Midulive no ve tu
  contraseña. También puedes pegar servidor y clave a mano abajo.") +
  `Login::Waiting` muestra "Autoriza en el navegador…" + botón cancelar +
  botón "Abrir de nuevo" por si el navegador no se abrió.
- Con cuenta: `status_box` con avatar/nombre, estado de acceso con color
  (`palette::ok/warn/error`), botón Desconectar, botón Reconectar si `expired`.
- Gate de acceso: si `NotApproved`/`never_applied`/`rejected`, banner con
  botón "Solicitar acceso" (`cx.open_url(APPLY_URL)`) y "Comprobar de nuevo"
  (re-probe `/info`); reprobar también cuando la ventana recupera el foco es
  opcional — no esencial en v1.
- Si `LegacyManual`: aviso "Tu cuenta tiene acceso RTMP clásico: copia servidor
  y clave desde el LIVE Center" + botón que abre `livecenter.tiktok.com/producer`.
- Selector de modo (solo con cuenta): dos botones tipo segmented o un dropdown
  "Automático (Streamlabs)" / "RTMP manual". En manual se ven los inputs de
  siempre; en automático se ocultan server/key y se muestran:
  - Input de título (persistido en `tiktok_settings.title`)
  - Picker de categoría (ver §3.10)
  - Switch/segmented de audiencia: "Todos" / "Contenido maduro"

En `src/ui/settings.rs`: los destinos ya iteran cards; engancha el bloque
TikTok donde hoy están `.when(linked, ...twitch...)` y
`.when(linked_youtube, ...youtube...)` (líneas ~634-643). Para saber si el
destino está "linked" usa `first_tiktok == Some(id)` como con las demás.
**OJO: `settings.rs` está en conflicto de rebase en el momento de escribir
este plan — trabaja sobre la versión post-rebase.**

### 3.10 Picker de categorías

Replica el patrón del editor de info de Twitch en `src/ui/live_panel.rs`
(`category_changed` → debounce → `search_categories` → lista → `pick`):

- Input `InputState`; al escribir, la selección anterior se invalida.
- Debounce ~300 ms; no buscar con menos de 2 chars (lista inicial: query
  "gaming", primeros 20, igual que las referencias).
- Resultados: `full_name`; al elegir, guardar `game_mask_id` + nombre.
- Opción fija "Other" al final de toda lista → `category_id = ""`,
  `category_name = "Other"`.
- Sin fuzzy-match ni auto-selección: lo no elegido explícitamente no se envía.

Si el picker completo se complica, la v1 puede salir con input de título +
Other por defecto, pero deja el picker como tarea de la fase 7, no lo
descartes.

---

## 4. Fases y commits (en orden; cada una verde antes de seguir)

Cada fase termina con: `forge test` en verde + commit. Mensajes en inglés
estilo repo. Las fases 1-4 no cambian comportamiento visible: son
infraestructura mergeable incluso si el resto se retrasa.

### Fase 1 — HTTP compartido: multipart + opciones

- `src/twitch/http.rs`: `Options`, `request_opt`, `Body::Multipart`.
- Tests: serialización multipart byte-exacta; defaults de `request()` sin
  cambios; parseo de `Content-Type` con boundary.
- Commit: `feat: multipart and per-request options in the shared HTTP client`

### Fase 2 — `src/tiktok` core sin UI

- `models.rs`, `api.rs`, constantes (`API_BASE`, `STREAMLABS_USER_AGENT`,
  `MAX_CATEGORY_QUERY_LEN = 25`, `APPLY_URL`, `LIVE_MONITOR_URL`,
  `PRODUCER_URL`, `DEFAULT_TITLE = "TikTok Live"`).
- `device_platform()` con tests.
- Parsers puros + fixtures JSON en línea (info aprobada, legacy, denied,
  relog, búsqueda de categorías sin campo id, start ok, start error
  `user_already_live`, errores con/sin `data.code`).
- Tests: truncado Unicode (25 chars multibyte — prueba con emoji/acentos),
  parseo tolerante de campos desconocidos/ausentes, redacción de `Debug` de
  token/key (assert que el secreto NO aparece en `format!("{:?}")`),
  clasificación de errores 401/403/406, `is_creation_uncertain`.
- Commit: `feat: typed Streamlabs TikTok API client`

### Fase 3 — Auth loopback PKCE

- `src/tiktok/auth.rs` según §3.4.
- Tests: verifier es 128 hex chars minúsculas y difiere entre instancias;
  challenge = base64url-no-pad del sha256 (compara con vector calculado a mano
  en el test); `auth_url` contiene todos los flags y el puerto; parseo de
  callback success/error/ruido (usa un `TcpStream` de loopback real en tests,
  como hace youtube si tiene ese patrón — si no, prueba el parser puro).
- `#[ignore]` test de humo documentado para validación manual real.
- Commit: `feat: Streamlabs loopback PKCE sign-in`

### Fase 4 — Config y migración

- Tipos de §3.6 en `src/config.rs`; `Config` extendido.
- Tests de migración/roundtrip/defaults. Test de que `config.json` redacta
  (si se imprime `{:?}` de Config no aparece el token).
- Commit: `feat: TikTok account and settings in config`

### Fase 5 — Entidad `TikTok` + tarjeta de ajustes (sin arranque aún)

- `src/ui/tiktok.rs` completo: login/logout/validación/access gate.
- `MainView::new` + `MainView::start` wiring; `settings.rs` tarjeta.
- Modo selector + inputs de título/audiencia persistidos.
- En esta fase el modo Streamlabs existe pero **emitir sigue yendo por la
  ruta manual** (el gate de arranque llega en la fase 6): la card muestra un
  aviso "la emisión automática se activará en una próxima actualización" solo
  si alguien lo activa antes de hora; mejor: no permitas elegir Streamlabs
  hasta la fase 6 (deja el selector oculto tras `cfg!(feature)` o constante).
  Decide lo simple: termina la fase 6 antes de publicar nada.
- Tests UI (patrón `src/ui/ui_tests.rs`): tarjeta muestra conectar; con cuenta
  fake muestra nombre; banner de acceso.
- Commit: `feat: connect a TikTok account through Streamlabs`

### Fase 6 — Ciclo de vida de emisión

- `src/tiktok/lifecycle.rs` + integración de §3.8.
- `destination_ready` y todos los call-sites de `is_configured`:
  `main_view.rs` (~líneas 531, 595, 3874, 3978), `settings.rs` (~331, 569,
  826), `config.rs` 2090, y `preflight_problems`.
- Ledger persistente + procesamiento al arranque + shutdown.
- Tests (sin red, con un mock del cliente por traits o funciones inyectadas —
  diseña `lifecycle.rs` para inyección):
  - create ok → engine recibe clon inyectado; `config` persistente intacta.
  - create ok + engine falla → end llamado una vez.
  - stop → end una vez; doble stop no repite.
  - end falla red → id queda en ledger; arranque siguiente lo reintenta.
  - cancel durante create → end del tardío.
  - CreationUncertain bloquea retry automático.
  - modo manual sin cambios (regresión).
- Commit: `feat: automatic TikTok live creation when streaming`

### Fase 7 — Picker de categorías y polish

- §3.10 completo, debounce, lista inicial, Other explícito.
- Links Live Center en `live_pages()` para el destino TikTok automático.
- Commit: `feat: TikTok category picker and live-center links`

### Fase 8 — Endurecimiento y QA

- Revisa la checklist de seguridad (§6) completa.
- QA manual con cuenta real (§7). Documenta resultados en el PR.
- Actualiza `README.md`/`docs/GUIDE.md` SOLO si la feature sale sin flag.
- Commit: `docs: TikTok Streamlabs setup and limitations`

---

## 5. Verificación continua

```bash
forge test                 # obligatorio tras cada fase (incluye UI headless)
cargo clippy --workspace   # el repo lo pasa limpio; no introduzcas warnings
```

No hay tests de red excepto `#[ignore]` documentados. Si necesitas probar el
cliente HTTP real, escribe un test ignorado estilo `twitch_endpoints` en
`src/twitch/http.rs`.

---

## 6. Checklist de seguridad (bloqueante para merge)

- [ ] `StreamlabsToken`/stream key nunca en logs, notificaciones, `Debug`,
      mensajes de error, ni snapshots de UI de test.
- [ ] No loguear la URL del callback ni la de exchange (contienen code/verifier).
- [ ] `config.json` sigue guardándose con `0600` (no tocar esa lógica).
- [ ] Sin redirects en exchange ni en llamadas API.
- [ ] TLS rustls con validación normal (el stack ya lo hace; no lo debilitar).
- [ ] El cuerpo de errores nunca se vuelca entero en UI si puede contener datos
      de cuenta; trunca y sanea.
- [ ] No leer archivos/tokens de la instalación de Streamlabs Desktop.
- [ ] 401 no borra el token: lo marca `expired` y pide reconexión explícita.
- [ ] Cabeceras construidas sin CRLF injection (el cliente ya sanea; no lo quites).

---

## 7. QA manual con cuenta real (antes de quitar cualquier flag)

Documenta cada resultado en el PR:

1. Login desde cero (navegador se abre, callback vuelve, cuenta validada).
2. Reinicio de app: sesión restaurada y validada sin re-login.
3. Cuenta sin acceso: banner correcto + link de aplicación funciona.
4. Cuenta legacy (`reason=2`): se ofrece manual, no automático.
5. Start/stop: la sala aparece en `livecenter.tiktok.com/live_monitor` y
   termina al detener. Verificar que no quedan salas zombie.
6. Matar la app (`kill -9`) en directo → al reabrir, el ledger cierra la sala.
7. Desactivar TikTok en caliente con otros destinos activos.
8. Activar TikTok en caliente.
9. Token revocado/caducado (401) → flujo de reconexión.
10. "Already live" desde otro dispositivo → mensaje accionable.
11. Emisión real visible con vertical canvas (TikTok es vertical — revisa
    `Platform::is_vertical` y que el destino use el lienzo correcto).
12. Modo manual de un usuario existente intacto tras actualizar (migración).

---

## 8. Riesgos conocidos (comunícalos en el PR/notes)

- API interna no documentada: puede romperse sin aviso. El modo manual es el
  fallback permanente.
- User-Agent de Streamlabs Desktop es suplantación de cliente necesaria para
  compatibilidad; puede violar ToS o ser bloqueada. No presentes Midulive como
  Streamlabs en ninguna UI.
- TikTok gatea el acceso y puede revocarlo; Streamlabs documenta suspensiones
  masivas y orientación a contenido gaming (≥50%).
- `CreationUncertain` es irreducible sin un endpoint de consulta: se mitiga
  con UX, no se elimina.
- Reconexiones RTMP mid-stream reusan la misma key sin nueva llamada — correcto
  según el diseño de Streamlabs Desktop.

## 9. Fuera de alcance (NO implementar)

- Chat de TikTok / viewer count (`chat_url` puede guardarse para futuro, nada más).
- Importar sesión de Streamlabs Desktop instalado.
- Keyring/Secret Service (queda como hardening futuro; encapsulado, eso sí).
- Flujos directos TikTok (LIVE Studio/Android con firma/proxy ffmpeg).
- Edición del título/categoría de un LIVE ya creado (no hay endpoint conocido;
  los cambios aplican al siguiente directo — indícalo en la UI con un texto).
