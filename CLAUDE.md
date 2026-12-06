# rtv — notas de arquitectura para trabajar en el repo

Reproductor de vídeo **para terminal** en Rust (≈ 11.9 k líneas en `src/`), con GUI opcional.
Decodifica con FFmpeg (`ffmpeg-the-third` 6.0), sincroniza al estilo **ffplay** (reloj maestro de
audio) y pinta con 6 backends de terminal: kitty, iTerm2, sixel, half-blocks, braille, ascii.
Licencia MIT/Apache-2.0. Código y comentarios en **inglés** (los comentarios son largos y explican
el *porqué* de cada bug histórico: léelos antes de "simplificar" algo). `todo.md` es el diario de
trabajo (tareas 1-7, Termux, red, GUI, CI) con diagnósticos y medidas.

## Compilar y probar

```bash
cargo build --release                      # binario oficial (lto=fat, panic=abort, strip)
cargo build --profile sandbox              # iteración rápida (sin LTO fat)
cargo build --release --features gui       # + ventana eframe/wgpu/egui (`rtv --gui`)
cargo build --no-default-features --features pulse   # Termux/Android (sin cpal)
cargo test --locked                        # 87 tests unitarios (clock, stretch, playback, snapshot, source, hls, hlsdvr, subs, tracks, twitch, rotation, info, chat, renderer, config, terminfo, color, decoder, stdin_spool)
python3 tests/run_all.py [target/release/rtv] [-k patrón] [--quick]   # integración en pty real (necesita ffmpeg en PATH, pyte)
cargo clippy --release --all-targets [--features gui | --no-default-features --features pulse]   # 0 avisos: mantenerlo
```

- Features: `default = ["cpal-audio", "pulse"]`, `gui` opcional. Sin `gui` el binario es idéntico.
- FFmpeg: crate `ffmpeg-the-third` 6.0 (admite FFmpeg 5.1–9.0); la doc/CI fijan **8.1.4**
  (`FF_SRC_VERSION`/`FF_WIN_TAG`/`FF_WIN_ASSET` en build.yml + `FF_VERSION` de build-termux.sh, en
  sincronía). Migrado desde 5.0 + 7.1.5 el 2026-12-06 (rama `ffmpeg-8.1`): solo cambió `subs.rs`
  (`subtitle::Rect::Text/Ass` → `rect.kind()` + `rect.text()/ass()`). FFmpeg ≥ 8.0 verifica TLS
  por defecto (Twitch por https probado) y necesita nasm (no yasm). Ojo al enlazar contra un FFmpeg no del sistema: hace
  falta `RUSTFLAGS="-L native=$FF/lib"` (otras crates meten `/usr/lib` antes) además de `FFMPEG_DIR`. **En esta máquina (Ubuntu,
  FFmpeg 6.1 del sistema, libavcodec 60) `cargo check`/`cargo test` funcionan** (verificado 2026-12-05).
- `Cargo.lock` está versionado y CI usa `--locked`. Ojo: pin quirúrgico de `windows 0.62.2` para
  `gpu-allocator` (sin él no compila la GUI en Windows).
- CI: `.github/workflows/build.yml` (manual o tag `v*`): linux x86_64/arm64, windows, macos x2,
  termux x2 (contenedor termux-docker), cada uno con FFmpeg 8.1.4 mínimo LGPL compilado/cacheado (Windows: BtbN; Linux compila además
  dav1d 1.5.1 porque el de Ubuntu 22.04 es 0.9.2 y FFmpeg 8 pide ≥ 1.0; macOS arm64 en `macos-15`;
  los vídeos de prueba de Termux se generan en el host: el ffmpeg de Termux pide `libcamera2ndk.so`),
  smoke tests en pty, red, dual input, rotación, GUI (Xvfb/Win32/Cocoa), empaquetado relocatable
  (RPATH `$ORIGIN`, `@executable_path`, DLLs junto al exe) + yt-dlp incluido. Job `release` publica.

## Mapa de módulos (`src/`)

| Módulo | Papel |
|---|---|
| `main.rs` | CLI (clap), hook de panic que restaura la terminal, `source::expand_inputs` (varias entradas/carpeta/playlist de YouTube → lista), `Prep` (por entrada: resolución yt-dlp/Twitch/HLS/DVR —la 1.ª **antes** de silenciar stderr—, silenciado de libav + `stderr_gate`, `Config`), bucle de lista según `player::Outcome` (Quit/Ended/Next/Prev; con varias entradas los errores se acumulan y se muestran al final), `--info` por entrada, o `gui::run(cfg, EntrySource)`. El DVR solo se arranca para **un** directo por proceso (estado global). |
| `playback.rs` | **Núcleo compartido** terminal/GUI: `Pipeline::open` (relojes + audio + decoder + gate), `AudioGate`, `seek_window`, `plan_frame` (aritmética ffplay: Show/Late/Wait, escalada por la velocidad), `LiveCatchup` (→ `CatchupStep{jump, speed, user_speed_reset}`), `SPEED_STEPS`/`next_speed`/`apply_speed`, `AbLoop`, `resume` (fichero `pos\tclave` en `$RTV_STATE_DIR` / `$XDG_STATE_HOME/rtv` / `%LOCALAPPDATA%\rtv`, 200 entradas; se guarda si 10 s < pos < dur−10, se borra al acabar), `probe_tracks`, `fmt_time`, `wall_now_f64`. |
| `player.rs` | Frontend terminal: `TerminalGuard` (raw, alt-screen, ratón, DECAWM off), bucle principal (input → hold → frame → sync → render → subs → HUD), layout, HUD con caché (+ `extra`: ⏩velocidad, 🔁A-B, [i/n]), resize, refine de calidad, pistas, página de ayuda (`?`/F1: `renderer.suppressed` + `HELP_VISIBLE` callan vídeo/HUD/subs; al cerrar se reutiliza el camino de resize). Velocidad: `user_speed` vs `applied_speed` (1.05 del catch-up), se aplica **tras** procesar los comandos. Paso de frame: pausa + `show_one_frame_paused` (atrás = `refine_at(pts − 1.5 frames)`), `step_realign` → al reanudar `master.set` + `audio.seek` + hold (como un aterrizaje). `SeekAbs` (reanudar, A-B) aterriza en keyframe ≤ target. Subs de imagen: `burn_bitmap_subs` antes de cada `draw` de frame nuevo. Define `Config`, `SubMode` y `Outcome`. |
| `config.rs` | `~/.config/rtv/config.toml` (`$XDG_CONFIG_HOME`, `%APPDATA%`, `RTV_CONFIG=ruta\|none`): subconjunto TOML plano sin crate; cada clave se convierte en `--opción` insertada ANTES de los args reales (clap se queda con el último → la CLI manda). Errores = warnings, nunca impiden reproducir. |
| `gui.rs` | Frontend ventana (feature `gui`): `PlayerCore::step()` replica la disciplina de `player.rs` sin terminal (velocidad, catch-up, paso de frame, A-B, reanudar, captura, desfase de audio; subtítulos de texto y de imagen, desfase de subs, cambio de pista de audio con `a`/`#`); `RtvApp` (eframe) sube el RGB como textura y dibuja OSD egui. Teclas de carácter (`[ ] . , + -`…) por `Event::Text` (independiente del layout). Lista: winit solo admite **un** event loop por proceso → `switch_entry` reabre el `PlayerCore` dentro de la misma ventana (pide la entrada a `main` con el `EntrySource`). Teclas extra: PgUp/PgDn ±60 s, f, m, rueda=volumen, doble clic. Chat en `egui::Panel::right` (el vídeo/OSD usan el `screen` que queda). |
| `color.rs` | Colorimetría para `Scaler` (decoder) y `snapshot::convert`: `info(frame)` → matriz `SWS_CS_*` (sin etiqueta: ≥720p = 709, si no 601), rango, HDR (PQ/HLG); `configure` (`sws_setColorspaceDetails`); HDR → RGB48 + `tonemap_rgb48` (LUT EOTF → 2020→709 → roll-off → sRGB); desentrelazado propio con `field_view` (vista de un campo, el escalado vertical hace el resto; el FFmpeg de CI no lleva avfilter) y `Deinterlace` auto/yes/no (`decoder::DEINTERLACE`); `YuvMeta` + `yuv_to_rgb` (matriz 3×4 del shader de la GUI) + `yuv_frame_to_rgb` (fallback CPU). |
| `gpu_video.rs` | GUI: con `decoder::YUV_OUT` el decoder entrega YUV420P (`RgbFrame.yuv = Some`) a tamaño **nativo** (`yuv_out_dims`: solo si la ventana es >2× menor encoge sws al encaje, porque el bilineal de la GPU haría aliasing; si ya es YUV420P par, se copian los planos sin sws) y el sampler lineal escala a la ventana; presupuesto de la cola = fuente × 1.5 B/px; tres texturas R8 + shader WGSL con la matriz/rango del frame, pintado con `egui_wgpu::Callback` (el OSD queda encima). Frames RGB (HDR, rotados, fuentes RGB, mientras hay subs de imagen activos) siguen por la textura egui. `YUV_OUT` se pone **antes** de abrir el pipeline (la cola tiene segundos de frames); si wgpu no está, `pump` convierte en CPU. `RTV_GPU_YUV=0` lo desactiva. |
| `thumbs.rs` | GUI: miniaturas al pasar el ratón por la barra (VOD). Hilo `rtv-thumbs` con su propio demuxer + decoder SW (arranca en el primer hover), solo atiende la última petición, keyframe ≤ t a 160 px con `snapshot::convert` + rotación, caché por cubeta (dur/150, ≥1 s, 300 entradas). |
| `mediakeys.rs` | Teclas multimedia / controles del escritorio con `souvlaki` (zbus): MPRIS en Linux (no Android) con nombre `rtv.instance<pid>`, SMTC en Windows (ventana oculta propia en un hilo); stub en el resto. Global `with(f)`; `poll()` → `MediaCmd`, `update` solo manda cambios (estado o salto > 1.5 s). `RTV_NO_MEDIA_KEYS=1`. |
| `stdin_spool.rs` | `rtv -`: al arrancar mueve el pipe de fd 0 a otro fd y pone `/dev/tty` (`CONIN$`) en su sitio; un hilo vuelca el pipe a un temporal (borrado al momento en Unix) y un servidor HTTP en 127.0.0.1 lo sirve con Range (mientras llega: `206` + `Content-Range: bytes N-` sin total). Así cada consumidor abre su propio contexto. Sin `--resume` ni subs automáticos. |
| `clock.rs` | `FfClock` (pts + instante, serial, `anchored`, `staleness`, `retarget`, `force_anchor`, `speed`: `now = pts + min(elapsed, staleness) × speed`; `set_speed` re-ancla en la posición actual → sin salto), `MasterClock` (audio si hay, si no vídeo; `set_speed` a ambos), `compute_target_delay` (ffplay + corrección suave propia), `vp_duration`. |
| `decoder.rs` | Hilo `rtv-decoder`: demux + decode + `sws_scale` a RGB24 + rotación. `DecoderHandle` (canal acotado por presupuesto ~48 MB, 4..64 frames; seeks por canal unbounded; resize atómico `AtomicU64`; `stop()` con join acotado 500 ms). Fallback HW→SW a mitad de stream. Generador de visualización sintética para ficheros **solo audio**. |
| `hwdec.rs` | Único sitio con FFI hwaccel: `HwPref`, orden por plataforma (CUDA primero si hay NVIDIA), `try_enable`, `get_format_cb` (estático `EXPECTED_HW_FMT` → un solo decoder por proceso), `transfer_to_ram` (NV12), diagnósticos volcados al salir con `--verbose`. |
| `audio.rs` | Hilo `rtv-audio-decoder`: demux + decode + `swr` a f32 estéreo al rate del dispositivo, recorte sample-accurate tras seek, cambio de pista en caliente (`AudioMsg::Switch`). Selección de backend (cpal / pulse; Termux → pulse primero). `AudioHandle.ctl: Arc<SinkCtl>`; `seek`/`switch_track` restan el desfase de audio. |
| `audio_backend.rs` | `SinkCtl` (atómicos compartidos con el sink: volumen, velocidad, desfase ms). `SinkFeeder::fill()` (común a ambos sinks): descarta chunks de serial viejo, gate de arranque, **time-stretch** (`Wsola`: con velocidad ≠ 1 o mientras le queden muestras; al volver a 1× vacía la cola en crudo con `take_raw`, sin corte), volumen, EMA de latencia (suelo = 1 periodo, techo 0.5 s), limitador ×1.02×velocidad, **un** `set_pts` por callback = pts oído (`pts_primero − (desfase + latencia) × velocidad`) **+ desfase**: el desfase se aplica en el reloj, no en el sonido. Backend PulseAudio por `dlopen(libpulse-simple)` con hilo escritor. |
| `stretch.rs` | `Wsola`: time-stretch WSOLA (ventana Hann periódica de 40 ms, salto de salida N/2, búsqueda ±15 ms gruesa ×4 + refino ±3, salto nominal = Ho × velocidad). Buffers fijos (`cap = 2·search + 2·ho + 2n`): **nunca reserva memoria en el callback**. A 1× usa la continuación exacta (bit-transparente). El PTS de cada bloque = `pts_at(nom)` y avanza `speed/rate` por muestra. |
| `snapshot.rs` | Tecla `s`: hilo `rtv-snapshot` que abre su propio contexto, seek (directo: `seek_live_backoff`), decodifica en SW hasta el frame con pts ≥ objetivo − 2 ms, sws bicúbico a RGB24 nativo + rotación, PNG propio (zlib de flate2, CRC32 a mano). `rtv-<nombre>-<h-mm-ss.mmm>.png` en `$RTV_SCREENSHOT_DIR` o cwd, sin sobrescribir. |
| `renderer.rs` | Backends + HUD. Todo frame va en un batch `?2026h…?2026l`; clear `2J` solo si cambia el layout. Kitty: ids A/B doble buffer, shm `t=s` en local (Linux `/dev/shm`, macOS `shm_open`; exige `KITTY_WINDOW_ID`), si no zlib `o=z` + base64 en trozos de 4096. iTerm2: BMP en memoria. Sixel: `AdaptivePalette` (histograma 4:4:4 sobre submuestreo; si la distancia L1 al de la paleta vigente ≥ 0.5 → median cut ≤255 colores; LUT 5:5:5 perezosa) + Bayer 4×4 suave + RLE; `RTV_SIXEL_PALETTE=fixed` = cubo 6×7×6. Blocks y **braille** comparten `paint_cells` (`Cell{fg,bg,glyph}`): **diff por celda entre frames** (`blocks_prev`; tramos cambiados, huecos ≤3 celdas se rellenan, SGR seguido en todo el frame; `RTV_BLOCKS_FULL=1` = repintado completo; tests con mini-emulador). Braille: 2×4 px/celda, puntos = píxeles con luma > media de la celda, fg/bg = medias de cada grupo, celda plana → espacio. Medido blocks: 4.6 → 0.74 MB/s. ASCII: rampa de luminancia. `truncate_to_width` por ancho unicode real. |
| `terminfo.rs` | Tamaño de celda: CSI `16t`/`14t` con timeout 20 ms (150 ms en Windows) solo para terminales en allowlist; si no 8×16. `query_graphics()` (Unix, en raw mode): consulta kitty `a=q` + DA1 (atributo 4 = sixel) solo si el entorno dio half-blocks y no hay `--backend`; termina al llegar DA1 (tope 200 ms); `RTV_NO_TERM_QUERY=1`. `O_NONBLOCK` por plataforma (0x4 en macOS/BSD). `adaptive_target_pixels`. |
| `input.rs` | crossterm: `poll_command()` (coalesce de resize y de clic/arrastre), `wait_event()` = espera interrumpible (clave para resize instantáneo). |
| `source.rs` | Clasifica la entrada: local / URL directa / sitio (yt-dlp: `$RTV_YTDLP` → PATH → junto al exe) / Twitch nativo. `open()` añade opciones de red y limpia `AVFMTCTX_UNSEEKABLE` en HLS. `start_offset()` (rebase de `start_time` solo en VOD). `expand_inputs`: carpeta → ficheros multimedia por extensión en orden natural (no recursivo); playlist de YouTube (`/playlist?` o `list=` sin `v=`) → `yt-dlp --flat-playlist --print url`. |
| `hls.rs` | `pick_variant` (master → mejor ≤1080p), opciones del demuxer hls (live_start_index -3, http_persistent, http_multiple, probes de 2 s), `http_get(_bytes)` vía avio (sin crates HTTP), `seek_live_backoff`, `LandingFilter` (ver Directos). |
| `hlsdvr.rs` | DVR local para HLS **en directo**: hilo `hlsdvr-dl` (playlist cada 0.7 s) que lanza hasta 6 hilos `hlsdvr-fetch` en paralelo + servidor HTTP mínimo en `127.0.0.1:puerto` con playlist EVENT creciente (`/live.m3u8`, `/seg/N`, `/init`). Cada fragmento es un `SegBuf` que se llena **en streaming** (incluye `#EXT-X-TWITCH-PREFETCH`): se lista en cuanto empieza a descargarse y el GET se sirve sin Content-Length según llegan bytes. Puntos de salto (`live_jump_point`), variantes (`switch_variant`, ABR por velocidad de descarga, `RTV_ABR=0`). Tope `RTV_DVR_MB` (512). Anuncios Twitch/SCTE-35 → HUD "📢AD". Estado en globales (`stats()`, `ad_playing()`, `EDGE`, `STARTS`). |
| `chat.rs` | `--chat` (solo `twitch.tv/<canal>`): hilo `rtv-chat` con IRC anónimo (`justinfanNNNN`, 6667, tags), reconexión con back-off, anillo de 200 mensajes + `generation()`. `sanitize` quita C0/DEL/C1/bidi (texto no confiable → terminal). `panel_lines`/`wrap_msg` para el panel del terminal (`player::draw_chat_panel`, a la derecha de `cols`; `term_cols` = ancho real, `video_cols()`), tecla `c`. |
| `twitch.rs` | Atajo nativo Twitch (GQL PlaybackAccessToken + usher) para canales y VODs (~0.3 s vs ~2.5 s de yt-dlp); si falla cae a yt-dlp. Parser JSON mínimo. |
| `subs.rs` | Softsubs: parsers SRT/ASS propios para ficheros y un hilo `rtv-subs` por pista embebida (demux con `AVDISCARD_ALL` en el resto). `SubTrack::query(t)` = búsqueda binaria. **Subs de imagen** (PGS/DVD/DVB/XSUB): `bitmap_rect` (FFI, PAL8 → RGBA; paleta 0xAARRGGBB nativa), eventos sin fin = inicio + 10 s recortados por el siguiente display set (también uno vacío); `query_images` + `blend_images` (promedio por área con cobertura, lienzo = `canvas` del codecpar o tamaño del vídeo). `find_external(video)`: `stem.srt|ass|ssa` y `stem.*.ext` junto al vídeo local (exacto primero) → ciclo de `j` tras `--sub`. |
| `tracks.rs` | Inventario de pistas de audio y subtítulos (texto e imagen, `is_bitmap_sub_codec`); `select()` para `--aid/--alang/--sid/--slang` (índice 1-based o prefijo de idioma). |
| `rotation.rs` | Display Matrix / tag `rotate` → `Transform`; se escala a dims traspuestas y se rota el RGB ya escalado. |
| `info.rs` | `--info`: informe del fichero (sin ANSI si stdout no es tty). |

`scripts/` (build-termux.sh, captura de GIFs de demo, sondas cpal/swr), `ci/` (smoke pty, audio Termux,
empaquetado de libs Termux — comentarios aún en español), `tests/` (integración Python en pty + `run_all.py`).

## Flujo de datos e hilos

```
main ─► source::resolve ─► hls::pick_variant ─► hlsdvr::start_if_live ─► player::run / gui::run
                                                                          │
  Pipeline::open ─┬─ audio::spawn ── hilo rtv-audio-decoder ─(AudioChunk, bounded 64)─► SinkFeeder
                  │                                           (cpal callback | rtv-pulse-writer)
                  │                                                  └─ audclk.set_pts(pts oído)
                  └─ decoder::spawn ── hilo rtv-decoder ─(RgbFrame, bounded por 48 MB)─► bucle main
                                                                    └─ vidclk.set_pts(pts mostrado)
  subs: hilo rtv-subs por pista embebida   ·   hlsdvr: hlsdvr-dl + hlsdvr-srv (+ 1 hilo por conexión)
  snapshot: hilo rtv-snapshot efímero por captura (su propio AVFormatContext + decoder SW)
```

Cada consumidor abre **su propio** `AVFormatContext` (probe de pistas, audio, vídeo, subs). Los
hilos de audio y vídeo reutilizan el contexto que su `spawn` ya abrió para el probe (antes eran ×2).

## Invariantes de sincronía (no romper)

1. **Seriales**: `master.set(t)` sube el serial de audclk y vidclk; el decoder tiene su propio serial
   (`seek_dir` lo sube). Lo que llegue con serial viejo se descarta (frames en el bucle, chunks en
   `fill()`, `set_pts` en el reloj). Los relojes nacen en serial 0 **sin anclar**: no llamar
   `master.set(0.0)` al arrancar.
2. **Orden de seek** (`player.rs` ~L585): `master.set(target)` → `dec.seek_dir(target, target > now)`
   → `pending_audio_landing = true`. El audio **no** salta todavía: al llegar el primer frame
   post-seek se hace `master.retarget(frame.pts)` + `audio.seek(frame.pts)` (aterrizaje en keyframe,
   estilo mpv). Hacia delante se aterriza en keyframe ≥ target (`ts..`) con `drop_until`; hacia atrás
   en keyframe ≤ target (`..=ts`). Unidades de `Input::seek`: **AV_TIME_BASE (µs)** y rango inclusivo.
3. **Hold**: con audio y reloj maestro sin anclar se muestra un frame y se espera
   (`held_frame_serial`); válvula de 1.5 s → `force_anchor()`. Al salir del hold re-anclar vidclk y
   `frame_timer`.
4. **Gate de audio**: el sink emite silencio sin consumir hasta que se muestra el primer frame
   (válvula 10 s). Así imagen y sonido arrancan juntos con entradas de red.
5. **Staleness** del audclk = 0.25 s: si el dispositivo deja de consumir, el reloj se congela y el
   vídeo espera.
6. `plan_frame` revierte `frame_timer` en `Late` (un drop no consume slot) y el llamador lo revierte
   en `Wait` si pospone el frame. Umbrales ffplay en `clock.rs` — no tocarlos sin medir.
7. **Live** (`duration` no finita o ≤0): HUD relativo a `live_start_pts`, seek limitado a la ventana
   DVR, salto de PTS >10 s sin seek = discontinuidad (anuncio) → re-anclaje del vídeo (ver Directos:
   con audio NO se hace seek del audio).
8. **Resize**: `dec.resize()` es un store atómico (no vacía la cola); el bucle reescala con nearest
   los frames con dims viejas; si el área **crece**, debounce 300 ms → `refine_at()` (re-decodifica
   desde ya con `skip_frame=NONREF` mientras hace catch-up; esos frames tardíos se muestran en vez de
   descartarse).
9. Cualquier cambio de sincronía va en `playback.rs` si aplica a ambos frontends (antes estaba
   duplicado y había que tocar dos sitios). El bucle de `player.rs` y `gui.rs::step()` siguen siendo
   paralelos: si cambias uno, revisa el otro.

## Variables de entorno

`RTV_SYNC_LOG=ruta` (una línea por frame: wall master pts avdiff drops dec_w dec_h; lo usan los tests) ·
`RTV_DEC_DEBUG`, `RTV_AUDIO_DEC_DEBUG`, `RTV_AUDIO_DEBUG` (logs por hilo) · `RTV_KITTY_NO_SHM=1` ·
`RTV_NO_DVR=1` · `RTV_DVR_MB=N` · `RTV_LIVE_CATCHUP=0` (desactiva el catch-up) / `=jump` (solo
saltos con umbral 1 s, el comportamiento anterior a 1.05x) · `RTV_LIVE_CUSHION=s` (colchón tras el borde para catch-up/→/ir al directo, def. 2.0) ·
`RTV_ABR=0` (sin bajada automática de calidad) · `RTV_BLOCKS_FULL=1` · `RTV_LIVE_START_SEGS=N` (fragmentos tras el borde al arrancar
un directo, def. 1) · `RTV_DVR_DEBUG=1` (traza del DVR; ver stderr solo con `--verbose`) ·
`RTV_YTDLP=ruta` · `RTV_SIXEL_PALETTE=fixed` · `RTV_NO_TERM_QUERY=1` · `RTV_CONFIG=ruta|none` ·
`RTV_STATE_DIR=dir` (ficheros `resume` y `settings` = volumen/velocidad de la última sesión; `--no-remember`) ·
`RTV_NO_MEDIA_KEYS=1` · `RTV_GPU_YUV=0` (GUI: YUV→RGB en CPU) · `RTV_SCREENSHOT_DIR=dir` ·
tests: `RTV_BIN`, `RTV_GUI_DISPLAY`, `RTV_MPV_MAX_RATIO`, `RTV_KEEP_TMP=1` (integration_live_hls,
integration_playback), `RTV_EXPECT_CATCHUP=1` (integration_live_hls: exige que actúe el catch-up).
Con `RTV_SYNC_LOG` en directo se escribe además `# LAT wall= pts= lat= ahead=` ~1/s (latencia real por PDT);
siempre `# SEEK …` y `# SPEED wall= speed=` (cada cambio de velocidad aplicada). Ojo: `wall` = segundos
desde el arranque de rtv (`wall_now_f64`), no época.

Teclas de directo: `l`/End = ir al directo, `v`/`V` = bajar/subir calidad, `c` = chat (con `--chat`).
`?`/F1 = ayuda (terminal y GUI). Reproducción (terminal y GUI salvo subs): `[`/`]` velocidad
(0.5–2, pasos `SPEED_STEPS`), Retroceso = 1x, `.`/`,` paso de frame, `b` A-B (solo VOD), `-`/`+`/`=`
desfase de audio ±50 ms, `z`/`x` desfase de subs ±50 ms (solo terminal), `s` captura PNG, `n`/`p`
(`>`/`<`) lista, `Tab` vista de la lista, RePág/AvPág capítulo ±1 (sin capítulos ±60 s), `d`
desentrelazado auto/sí/no, `a`/`j`/`z`/`x` también en la GUI. CLI: `--speed`, `--resume`, `--volume`,
`--no-remember`, `--deinterlace`, `--loop-playlist`, `--shuffle`, `-` = stdin (también en config.toml).
Precedencia de volumen/velocidad: sesión en curso (lista) > CLI > fichero `settings` > defecto.

## Directos HLS (aprendido midiendo con Twitch, 2026-12-06)

- **Seek del demuxer hls de libav**: ignora la dirección; abre el fragmento del target y descarta
  paquetes hasta el primer keyframe con **DTS ≥ target** → aterriza hasta 1 GOP *después*. Por eso
  `hls::seek_live_backoff` pide `target − 2.5 s` (con reintentos más finos si da error antes del primer
  fragmento) en seeks hacia atrás/refine (vídeo) y en todos los del hilo de audio (luego recorta).
  Límite conocido: el **primer GOP** de la ventana DVR es inalcanzable (rechaza ts < DTS del primer
  paquete y se salta ese keyframe).
- **Latencia**: `hlsdvr::latency_at(pts)` = ahora − PDT del frame (offset PDT↔PTS del primer PES de
  vídeo de cada fragmento TS). Se ve en `--stats` como `lat`; `buf` = segundos descargados por
  delante. Arrancar 3 fragmentos atrás daba ~8.7 s; en el último oficial ~3.8 s; con el DVR en
  streaming (prefetch servido según llega) ~3.1 s, y tras el catch-up ~1.6-2.8 s estable.
- **Prefetch de Twitch**: los `#EXT-X-TWITCH-PREFETCH` se emiten al ritmo de codificación (cabeceras a
  ~1.5 s, luego ~2 s de cuerpo chunked). Todas las variantes comparten MEDIA-SEQUENCE y PDT. Un
  fragmento debe listarse en cuanto está en vuelo: listarlo al tener bytes daba micro-parones de
  0.13 s en cada frontera cerca del borde.
- **Catch-up** (`playback::LiveCatchup`, ambos frontends): cada parón sumaba latencia para siempre
  (3.5 → 5-6 s). Si "sigue el directo" y `exceso = ahead − cushion ≥ 1 s` durante 2 s → **1.05x**
  (audio con time-stretch, sin cambio de tono) hasta `exceso ≤ 0.25 s`; solo con `exceso ≥ 6 s`
  durante 4 s (cooldown 10 s) salta a `hlsdvr::live_jump_point(now, cushion)` si gana ≥ 0.5 s
  (`RTV_LIVE_CATCHUP=jump`: solo saltos, umbral 1 s = comportamiento anterior). El 1.05x solo
  se aplica si el usuario está a 1x; una velocidad del usuario > 1x vuelve a 1x cuando
  `exceso < 0.25 s` (se quedaría sin colchón). Los puntos de salto son inicios de fragmento
  (empiezan en keyframe) − 0.2 s cuyo primer byte llegó hace ≥ 0.8 s. Deja de seguir con ← o
  pausa; vuelve al llegar al borde. Colchón 2.0 s: con 0.5-1.0 la latencia bajaba a ~0.6 s pero
  con parones de ~1 s. Medido (salto): parón de 4 s → lat 8.1 s → ~1.6-3.3 s. Medido (1.05x, origen
  falso con `RTV_LIVE_CUSHION=0.5`): pendiente de PTS 1.054, |avdiff| p95 1.6 ms, vuelve a 1x. Con
  el colchón de 2 s y fragmentos que llegan **enteros** (origen falso) `ahead` es un diente de
  sierra de 2 s y el exceso solo toca 1 s en el pico → no actúa; con el prefetch en streaming de
  Twitch `ahead` es continuo.
- **Borde de `seek_window` en directo** = máx(último decodificado, `live_jump_point(hi, cushion)`). → que avanza
  < 0.5 s se ignora (`live_seek_is_noop`): un seek adelante cae en el keyframe SIGUIENTE, aún
  inexistente (eran ~1.9 s congelado por pulsación).
- **Interrupt callback** (`hls::InterruptGuard`, hilos de vídeo y audio en directo): con un seek
  pendiente aborta el `av_read_frame` bloqueado en el borde (hasta 1 fragmento). El hilo de audio
  va ~1.4 s por delante (64 chunks), así que con latencia baja casi siempre está bloqueado ahí.
- La playlist local sirve `TARGETDURATION:1` (el demuxer duerme target/2 entre recargas vacías; con
  el 6 de Twitch eran parones de hasta 3 s en el borde) y se abre con `live_start_index=0`
  (todos los consumidores arrancan en el mismo fragmento).
- Discontinuidades en directo (2026-12-06, medido con `tests/integration_live_hls.py`): **con audio no
  se toca el audio**: cruza la misma discontinuidad en su propio stream y el sink reinicia el limitador
  ×1.02 cuando un chunk salta >0.5 s del esperado (`expected_next_pts`); mientras tanto |diff| > 10 s
  (NOSYNC) y el vídeo va a su ritmo natural. Antes se hacía `master.set` + `audio.seek(frame.pts)` y el
  audio aterrizaba en otro sitio (congelado de 7.5 s al volver de un anuncio). Sin audio: `master.set()`.
- **Anuncios de Twitch y `playerType`** (medido 2026-12-06): `twitch.rs` pide el token con
  `playerType: "embed"` (así desde 1.0.0) y con eso usher **no cose anuncios** en la playlist: 0 marcas
  `twitch-stitched-ad`/`Amazon|…` en 13 pruebas (4 de 6 min) en canales partner grandes, con UA de
  Lavf o de Chrome. Con `"site"` (la web y yt-dlp) hay preroll de ~30 s a los 0.3-4.6 s en 8/9. El
  token dice `show_ads/server_ads: true` en ambos casos; decide solo el playerType (no el UA).
  Hipótesis: el reproductor embed real pone los anuncios en cliente. **No cambiarlo a "site"**
  pensando que es un error. Si se cae al fallback de yt-dlp (usa "site") sí puede salir el preroll
  (se detecta y se muestra 📢AD). Midrolls con embed: no observados, no verificados. Es decisión de
  Twitch y puede cambiar sin tocar rtv.
- **Seeks con una discontinuidad en la ventana DVR**: el demuxer hls elige fragmento sumando EXTINF desde
  el primer PTS y descarta por DTS **real** (vídeo con BACKWARD: desde el inicio del fragmento; audio:
  desde el ts pedido) → con un anuncio de por medio, el PTS del anuncio (5000 vs 30) pasa cualquier
  "≥ target" y se aterriza DENTRO del anuncio. `hls::LandingFilter` (vídeo y audio, solo live): tras un
  seek a T se tiran los paquetes con PTS fuera de [T−10, T+10] hasta que llega uno dentro (keyframe en
  vídeo); válvula de 3000 paquetes.

## Gotchas conocidos

- `c_char` es `u8` en ARM: usar siempre el alias, nunca `[0i8; N]`.
- `SwsCtx::run` dimensiona el frame de salida una sola vez → recrear el frame **junto** con el contexto
  (`Scaler`). `SwrCtx::run` igual → `resample_frame` crea un frame nuevo con capacidad holgada.
- Un `AVCodecContext` que falló `avcodec_open2` con hwaccel no se reutiliza: el camino SW usa uno nuevo.
  AV1: el decoder por defecto (libdav1d) no expone hwaccel → se prueba el nativo `av1`.
- `release` usa `panic=abort`: el hook de `main.rs` restaura la terminal y escribe en `/dev/tty`.
- Los `eprintln!` durante la reproducción van a `/dev/null` salvo `--verbose`.
  También en la GUI: `main` saca `saved_stderr` de `Prep` antes de moverlo al closure de entradas
  y lo restaura si `gui::run` falla (si no, el error de ventana se perdía). Las sondas de terminal
  (`query_graphics`, `probe_cell_px`) leen stdin y se tragaban teclas: se hacen una vez por proceso.
- Windows: nunca sondear CSI 16t fuera de Windows Terminal; `GetStdHandle` declarado con la misma
  firma en `main.rs` y `terminfo.rs`.

## Observaciones de la revisión (2026-12-05)

Resuelto el 2026-12-06: refine en directo (usaba `duration` → `refine_at(0)`; ahora `seek_window` +
back-off), kitty shm 0600 con `create_new`, `hlsdvr` con `Arc<[u8]>` y Content-Type según init,
README con todos los módulos, comentario en español de `player.rs`.

Resuelto también el 2026-12-06 (ver `mejoras.txt`): DVR en streaming y paralelo, catch-up, ir al
directo, cambio de calidad + ABR, chat de Twitch, diff de blocks, callback de audio sin `free` ni E/S
(los `Vec` vuelven por `audio_backend::recycle_channel`, el log va a un hilo `rtv-audio-log`), una
apertura menos por hilo. Un pool de buffers para los frames RGB se midió (fallos de página y CPU
iguales: glibc ya recicla esos bloques) y se descartó; solo se quitó el relleno a cero de
`build_rgb_frame`.

Resuelto el 2026-12-06 (mejoras 2 y 12-18): velocidad 0.5-2x con time-stretch WSOLA, catch-up a
1.05x, paso de frame, A-B, `--resume`, listas, captura PNG, subs de imagen + autodetección de
externos, desfase de audio/subs. Tests: `tests/integration_playback.py` y la variante
`integration_live_catchup` de `run_all.py`. Migración a FFmpeg 8.1.4 fusionada en `main` (CI 7/7).

Resuelto el 2026-12-06 (revisión de mejoras): colorimetría + HDR + desentrelazado (`color.rs`),
GUI con subs/desfase/pistas/miniaturas/YUV en GPU, capítulos, teclas multimedia, stdin, lista en
bucle/aleatoria/vista, volumen y velocidad recordados. PGS real probado: `tests/integration_pgs.py`
escribe un `.sup` a mano (PCS/WDS/PDS/ODS con RLE) y lo mete en un MKV. Tests nuevos en build.yml
(job linux, paso "Feature tests").

Pendiente:
- Chat de otras plataformas (YouTube, Kick).
Resuelto el 2026-12-06: escalado de la GUI en GPU (decoder a tamaño nativo; hilos del decoder 5 % → 2 %
de CPU con 1080p30 en ventana 1280x720; diferencia media con el camino sws 3.4/255, solo en bordes).

Resuelto (2026-12-06): "← en directo con audio tarda 2-3 s" — medido en Twitch con audio: ←/→ aterrizan
en 30-130 ms, sin parones > 0.4 s, avdiff de pocos ms. Integración: el fixture h264 de `run_all.py` usa
`-g 60` (el GOP por defecto de 8.3 s daba falsos fallos en integration_sync / mouse_seek). Terminal y
calidad de `mejoras.txt` (19-22, 24) hechos.

Mejoras de diseño posibles:
- `ci/` y `scripts/` ya en inglés (la sección "Español" de las notas de release en build.yml es
  intencionada).
- `tests/integration_start_offset.py` daba un falso "no sale con q" (carrera EIO/poll); arreglado.
