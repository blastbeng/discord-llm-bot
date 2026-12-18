# discord-llm-bot

Two chat bots (Discord and Telegram) written in Rust that turn text into spoken
audio with a fixed, deliberately rude personality, and play it in a Discord
voice channel or send it as a Telegram audio file.

The Discord bot is the main product: slash commands, a real voice-channel
connection (Serenity + Poise + Songbird), audio effects applied to the
synthesised speech, automatic joining of occupied channels, occasional
eavesdropping on live conversation, a MyInstants soundboard, and voice cloning.
The Telegram bot mirrors the "text → speech" half over long polling.

Both bots share one SQLite sentence database and one MP3 cache, mounted from the
host, so the two front-ends reuse each other's generated audio and personality.

## Architecture

| Service | Stack | Purpose |
|---------|-------|---------|
| `discord-llm-bot` | Rust — Serenity, Poise, Songbird, sqlx | Discord slash-command bot with voice playback |
| `telegram-bot` | Rust — teloxide, sqlx | Telegram bot (long polling) that replies with text and audio files |

Two source trees build two independent binaries (`bot/` and `telegram-bot/`),
each with its own Dockerfile (multi-stage, `cargo-chef` dependency caching,
`debian:trixie-slim` runtime with `ffmpeg` and `praat`).

Shared volumes:

- `./config` — the SQLite database (`config/discord-bot.sqlite3`) with the
  sentence corpus and the voice-clone registry.
- `./audios` — the generated MP3 cache (only when `SAVE_MP3_ON_DISK=true`).
- `/tmp/discord-llm-bot` — temporary uploads and on-demand audio.

### Text-to-speech pipeline

1. `tts.rs` requests MP3 bytes from the Google Translate TTS endpoint (or from
   fish.audio when a cloned voice is selected), retrying on transient failures.
2. `audio_effects.rs` decodes the MP3, applies the requested effect
   (`chipmunk`, `demon`, `woman`), renormalises the level and re-encodes the
   result.
3. `tts.rs` caches the file in `audios/` (named by a hash of voice + effect +
   text) with ID3 metadata, so replaying the same sentence never calls the TTS
   service again. With `SAVE_MP3_ON_DISK=false` the file goes to a temp path and
   is deleted after playback.
4. Songbird plays the file in the voice channel at the current volume, or the
   Telegram bot uploads it as an audio file.

A background task (`generator.rs`) walks the sentence database and pre-generates
cached MP3s for the most used sentences, so the common phrases are instant.

### Sentence database

`database.rs` owns the SQLite schema and the sentence corpus:

- `sentences` — the phrase pool, with `usage_count` / `last_used_at`.
- On first start the table is populated from `config/sentences.txt`
  (one sentence per line); later starts diff the file against the database and
  insert or update changed rows.
- `insert_sentence` upserts user-generated phrases, so new material learned at
  runtime (LLM output, `/speak` text) feeds the personality pool.
- `select_sentences_for_generation` and the weighted random selection used by
  `/random` avoid repetitions while still favouring popular phrases.

### LLM integration

`llm_chain.rs` is the only place that talks to a language model. It speaks the
OpenAI-compatible `/v1/chat/completions` protocol, so any gateway works
(LiteLLM, Ollama, OpenRouter, Groq, vLLM, …). Configuration:

```dotenv
LLM_ENDPOINTS=http://gateway:4000/v1   # first entry wins
LLM_API_KEYS=sk-...                    # first entry wins
LLM_MODELS=openrouter/free,gemini/*,groq/*,ollama-cloud/*,cloudflare/*
```

`LLM_MODELS` is an **ordered chain**, comma-separated. Each entry is either:

- a model id sent verbatim to the gateway (`openrouter/free`), or
- a **provider surface** written `provider/*`, which is expanded at request time
  into every model that provider exposes, read from the gateway catalogue
  (`/v1/models` joined with `/v1/model/info`). The catalogue is cached for five
  minutes; a failed read is retried after thirty seconds. Embedding and
  audio-only entries are filtered out.

For every request the module:

1. Builds the candidate list, expanding surfaces and dropping model ids that are
   currently resting.
2. Orders candidates by observed health: models that recently answered come
   first, unknown models in the middle (shuffled), recently failed models last.
3. Tries them one by one within a per-ask attempt budget and a global deadline.
   Per-request timeout, per-group attempt limits and a hard deadline keep a
   broken gateway from stalling a command.
4. On `finish_reason: length` it retries the same model with a larger token
   budget (a small ladder, so reasoning models can finish their answer).
5. Extracts the answer from either `content` or reasoning-model variants, retries
   once without `response_format` if the gateway rejects JSON mode, and rejects
   empty answers.

**Exponential incremental blacklist.** Failures attributable to a model
(timeout, 5xx, malformed/empty answer, 400/404/413/422) accumulate per model id
and put it to rest for a backoff that starts at 30 s and doubles up to 12 h, with
random jitter to avoid synchronised retries. Two consecutive attributable
failures are needed in the normal case (one if the model already has a history);
after 12 strikes it stays down. An hour without failures forgives the record
(one strike is forgiven gradually), so a recovered model returns to service on
its own. Errors that say nothing about the model are not counted: connection
failures cost nothing, and a 429 (quota exhausted) only pauses that id for five
minutes — no strike is charged. 401/402/403 (bad key, no credit, permission) are
about the account, so they rest the whole provider surface for five minutes
instead of blacklisting individual models one by one. Ids the gateway lists but
that cannot answer a chat request (TTS, ASR, image, embedding endpoints — by
declared mode or by unambiguous name) are filtered out of a surface before any
request is spent on them.

The module is shared by both bots (identical copy in each crate, no cross-crate
dependency). `llm.rs` builds the task-specific prompts on top of it — answer,
translate, goodbye, welcome, "here I am", eavesdrop — each with its own
temperature, length limit and refusal detection. Prompts feed a sample of
database sentences as few-shot style context, so every answer sounds like the
bot's established personality. If no LLM is configured the bots degrade
gracefully: automatic phrases fall back to random database sentences and LLM
commands report that the feature is unavailable.

## Running

Images are built and published by GitHub Actions
(`.github/workflows/docker.yml`): every push to `main` builds
`blastbeng/discord-llm-bot:latest` and `blastbeng/telegram-llm-bot:latest` (plus
a commit-SHA tag for rollbacks). Each image is multi-arch (amd64 + arm64): both
architectures are built on native runners and merged into one manifest. A manual
run from `main` publishes as well; pull requests build without pushing. The
compose file only pulls — there is no local build path.

```bash
cp .env.sample .env
cp .env.telegram.sample .env.telegram
# edit both files (tokens, admin ids, gateway, fish.audio key …)
docker compose up -d
docker compose logs -f discord-llm-bot
```

Updating is `docker compose pull && docker compose up -d`.

Repository secrets needed by the workflow: `DOCKERHUB_USERNAME` and
`DOCKERHUB_TOKEN` (an access token with read/write scope).

## Discord commands

| Command | Description |
|---------|-------------|
| `/join` | Join the caller's voice channel |
| `/leave` | Leave the voice channel |
| `/stop` | Stop the current playback |
| `/speak <text> [voice] [effect]` | Synthesise and play text |
| `/random [search] [voice] [effect]` | Play a random sentence, optionally filtered by text |
| `/ask <question> [voice] [effect] [text_only] [web_search]` | Ask the LLM; speak the answer unless `text_only` is true. Conversation history is persisted per guild, and `web_search` can be toggled per request |
| `/translate <text> <lang> [voice] [effect] [text_only]` | Translate via LLM, then speak (or reply in text with `text_only`) |
| `/joke [voice] [effect]` | Fetch a random joke and speak it |
| `/soundboard <search> [effect]` | Search MyInstants and guild uploads, play a sound; favorites shown first and last effect remembered |
| `/soundupload <file> [name]`, `/soundpreview <search> [effect]`, `/soundcleanup [hours]` | Upload a local sound (validated size/format), preview an effect as an attachment, and clean old cached soundboard files (admin) |
| `/audio <file>` | Play an uploaded audio file |
| `/play <url>`, `/playnext <url>` | Play or queue a direct audio file, HTTP radio stream, HLS playlist, or (with `YTDLP_ENABLED=true`) yt-dlp link / text search |
| `/musicsearch <query> [spotify]` | Search YouTube via yt-dlp, or Spotify metadata when configured |
| `/playlist <urls>` | Queue a YouTube/Spotify playlist or comma/newline-separated URLs |
| `/queue`, `/skip`, `/pause`, `/resume`, `/nowplaying` | Show and control playback |
| `/loop <off\|track\|queue>` | Set the queue loop mode |
| `/queue-remove <position>`, `/queue-clear`, `/queue-shuffle` | Manage the upcoming queue |
| `/volume <0-100>` | Set playback volume |
| `/ping`, `/health` | Latency and runtime metrics |
| `/stats` | Database, cache, CPU/RAM, uptime, LLM chain size |
| `/help` | Interactive, categorised help |
| `/nickname @user [nickname]`, `/tempnick @user <nickname> <minutes>` | Rename a member, or rename temporarily and restore automatically |
| `/move @user <channel>`, `/disconnect @user`, `/move-all <from> <to> [confirm]` | Move or disconnect voice members; mass-move requires confirmation |
| `/voicemute @user [enabled] [minutes]`, `/voicedeaf @user [enabled] [minutes]` | Server-mute/deafen a member in voice, optionally with an expiry |
| `/movebot [channel]` | Move the bot to a voice channel, or back to the previous one |
| `/allow @user\|@role [hours]`, `/deny @user\|@role`, `/access-list [page]` | Manage per-guild bot access (with optional expiry) |
| `/eavesdrop`, `/eavesdrop-exclude [channel] [exclude]`, `/tempvoice <action>` | Per-guild eavesdrop and temporary-room controls |
| `/createvoice`, `/myvoices`, `/deletevoice` | Voice cloning (see below) |
| `/poll <question> <options> [duration_minutes]` | Create a persistent button poll (2-10 options separated by `\|`, `;` or newlines); results update on vote and at expiry |
| `/remind <when> <text> [private] [voice] [effect]`, `/reminders`, `/remind-cancel <id>` | Persistent reminders (`30s`, `10m`, `2h`, `1d`, `1h30m`) delivered as text or optionally spoken in the user's voice channel |
| `/schedule <when> <message> [recurrence] [channel]`, `/schedules`, `/schedule-cancel <id>` | Persistent channel messages scheduled once, daily or weekly (admin only, guild timezone offset) |
| `/define <term>` | Dictionary lookup via dictionaryapi.dev (cached) with LLM fallback |
| `/uptime` | Show bot uptime |
| `/reset-chat` | Clear the persisted LLM conversation history |
| `/settings` | Show effective per-guild settings |
| `/restart`, `/rename`, `/avatar` | Admin only, home guild only |
| `/clone @user <name>` | Owner-only command (server owner or `ADMIN_ID`; hidden from non-admins in Discord): record a user live and clone their voice |

Right-click a user → Apps also exposes `Rename user`, `Move user` and
`Disconnect user`. Right-click a message → Apps → `Translate message`
translates the message as text (no voice required) to `TRANSLATE_REPLY_TARGET`.

Every audio command accepts `effect=none|chipmunk|demon|woman|random` and an
optional voice; `random` picks a real effect (or none) uniformly.

### Automatic voice behaviour (opt-in)

With `AUTO_JOIN_VOICE=true`:

- the bot joins a channel when a human joins it (if it has connect + speak
  permission), and moves only when it would otherwise be left alone;
- it speaks a short LLM-generated welcome when someone joins, and a goodbye when
  someone leaves (`AUTO_JOIN_WELCOME` / `AUTO_JOIN_GOODBYE`);
- it may announce itself on join (`AUTO_JOIN_HERE_I_AM`, throttled per user);
- it disconnects after being alone for `AUTO_JOIN_IDLE_DISCONNECT_SECS`.

### Voice eavesdropping (opt-in)

With `VOICE_EAVESDROP_ENABLED=true` the bot periodically records a short snippet
of a random speaker in its channel (Songbird voice receive), transcribes it with
the fish.audio ASR endpoint, and sends the transcript plus username to the LLM so
the roast reacts to what was actually said. Without a fish.audio key it still
comments, based on the username alone. The interval is randomised between
`VOICE_EAVESDROP_MIN_SECS` and `VOICE_EAVESDROP_MAX_SECS`. The toggle is stored
per guild in SQLite; `/enable` and `/disable` change it without a restart, and
`/eavesdrop-exclude` removes specific voice channels from eavesdropping. The bot
posts a short announcement in a channel the first time it starts listening
there.

### Temporary voice rooms (optional)

Set `TEMP_VOICE_CREATE_CHANNEL_ID` to a lobby voice channel: joining it creates
a private temporary room owned by the user. Rooms are persisted in SQLite,
restored or cleaned up on startup, and limited by `TEMP_VOICE_MAX_ACTIVE`
(default 1) and `TEMP_VOICE_COOLDOWN_SECS` (default 30). Owners manage their room
with `/tempvoice` (`rename`, `lock`, `unlock`, `limit`, `kick`, `delete`).

### Self-healing

Two guards run before every playback: if a moderator voice-muted the bot it
unmutes itself, and if the bot is under a guild timeout it clears its own
timeout — each only when its role permissions allow it. This keeps the bot
functional in servers where it holds elevated permissions.

### Other behaviour

- Per-user command cooldowns that answer with a randomised, in-character
  "spam" line when a user fires commands too fast.
- `sendable` text is truncated to 200 characters before TTS, matching the
  command limit.
- Refusal detection: answers that look like a model refusal are discarded and the
  next model in the chain is tried, so a safety-tuned model in the chain cannot
  break the bot's voice.

## Telegram bot

Long polling (no webhook, no public URL). One message handler, with short
aliases:

```
/speak <text> [--voice X] [--effect Y]     (/s)
/random [search] [--voice X] [--effect Y]  (/r)
/ask <question>                            (/a)
/translate <text> <lang>                   (/t)
/joke                                      (/j)
/stats
/myvoices
/createvoice <name>   (attach an audio file)
/deletevoice <name>
/help                                      (/h, /start)
/buttons            — reply keyboard with the common commands
```

Any plain message that is not a command is treated as `/ask`. `TEL_ENABLED`
must be `true` for the process to poll at all; when `false` the container stays
alive but idle. `TEL_ALLOWED_CHATS` restricts the bot to a list of chat/group
ids.

## Voices and effects

- **Voices**: `Google` (default, translate TTS) and any user-created clone.
  `/random` and every automatic path always use Google; clones are opt-in only.
- **Effects**: `chipmunk` (tape pitch-up), `demon` (down-shift plus low-pass),
  `woman` (phase-vocoder M→F conversion with a spectral tilt and breathiness
  layer). All effects are implemented in-process in `audio_effects.rs`; the
  pitch/formant work uses the external `praat` binary when an effect needs
  high-quality formant shifting, falling back to pure DSP when it is missing.

## Voice cloning (fish.audio)

Zero-shot cloning runs on the [fish.audio](https://fish.audio) cloud API, so no
model is hosted locally. The bots keep only a name → model-id registry in the
shared SQLite database; the cloud account holds the actual private models.

- `/createvoice <name>` with an attached 10–30 s clean speech sample registers a
  new voice (fast train mode → usable immediately).
- `/myvoices` lists them, `/deletevoice <name>` removes cloud model and registry
  entry. Names are namespaced per owner (`discord:<id>`, `telegram:<id>`), so
  different users can reuse the same name.
- `FISH_AUDIO_API_KEY` enables the feature; without it the three commands reply
  that cloning is unavailable. `FISH_AUDIO_TTS_MODEL` selects the synthesis
  model, `FISH_AUDIO_BASE_URL` overrides the endpoint (testing only), and
  `VOICECLONE_SHARED_OWNER` sets the fallback owner when no user context exists.

## Configuration

Everything is read from the process environment (`.env` for the Discord service,
`env_file: .env.telegram` for Telegram). Both sample files document every
variable; the highlights:

| Variable | Purpose |
|----------|---------|
| `BOT_TOKEN`, `GUILD_ID`, `ADMIN_ID` | Discord token, home guild, admin user (Discord) |
| `TEL_ENABLED`, `TELOXIDE_TOKEN`, `TEL_ALLOWED_CHATS` | Telegram switch, token, allowlist |
| `LANG` | `ita` or `eng` — replies, prompts and TTS language |
| `LOG_LEVEL` | `trace` … `error` |
| `DATABASE_URL` | SQLite path, defaults to `sqlite:config/discord-bot.sqlite3` |
| `TMP_DIR`, `SAVE_MP3_ON_DISK`, `MAX_AUDIO_FILE_SIZE_MB` | audio handling |
| `LLM_ENDPOINTS`, `LLM_API_KEYS`, `LLM_MODELS` | gateway, key, model chain |
| `LLM_TIMEOUT_MS`, `LLM_DEADLINE_MS` | per-request timeout, per-command deadline |
| `LLM_ATTEMPTS_PER_ASK`, `LLM_ATTEMPTS_PER_GROUP` | attempt budgets |
| `LLM_BLACKLIST_BASE_MS`, `LLM_BLACKLIST_MAX_MS`, `LLM_BLACKLIST_FORGIVE_MS` | backoff shape |
| `LLM_GROW_STEPS` | steps of the token-grow ladder on truncated answers |
| `AUTO_JOIN_*` | automatic join / welcome / goodbye / here-I-am / idle disconnect |
| `VOICE_EAVESDROP_*` | eavesdrop switch and interval |
| `TEMP_VOICE_CREATE_CHANNEL_ID`, `TEMP_VOICE_MAX_ACTIVE`, `TEMP_VOICE_COOLDOWN_SECS` | temporary voice rooms and anti-spam limits |
| `FISH_AUDIO_*`, `VOICECLONE_SHARED_OWNER` | voice cloning |
| `YTDLP_ENABLED`, `YTDLP_PATH`, `MUSIC_PLAYLIST_MAX`, `SPOTIFY_CLIENT_ID`, `SPOTIFY_CLIENT_SECRET` | radio/HLS, YouTube/Spotify search and playlists |
| `SOUNDBOARD_UPLOAD_MAX_MB`, `SOUNDBOARD_UPLOAD_DIR` | soundboard local uploads |
| `SCHEDULER_UTC_OFFSET_MINUTES`, `SCHEDULE_MAX_PER_GUILD` | scheduled messages timezone and per-guild limit |

Nothing in the repository contains credentials: `.env`, `.env.telegram`,
`config/` and `audios/` are git-ignored, and the workflow reads Docker Hub
credentials from repository secrets.

## Development

```bash
cd bot            # or telegram-bot
cargo build
cargo test
```

`./build.sh` and `./run.sh` wrap `cargo build` / `cargo run` for the Discord bot
(debug, release, clean, direct-run). The Docker images are produced by CI; a
local `docker compose build` is intentionally not wired up.

Both crates expose unit tests for the audio DSP (resampling, stretching, effects)
and for the LLM chain (surface parsing, chain entries, response extraction,
which failures count against a model).

## License

MIT
