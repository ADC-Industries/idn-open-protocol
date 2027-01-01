/*
 * idn_voice_client.h: the C ABI of IDN Voice's client library (crate idn-voice-client,
 * src/ffi.rs; spec/extensions/idn-voice.md §V.13, §V.14; the protocol in
 * docs/VOICE-CLIENT.md). Written by hand to match src/ffi.rs.
 *
 * A handset app (a fleet app on Android, e.g. for the Inrico B01) is a Voice client through
 * it: the library connects (QUIC on IDN's link first, the WebSocket otherwise), keeps
 * the session across dropped links (resume), codes the microphone (Opus) and plays the
 * channels (each talker at a delay of its own, mixed).
 *
 *   - One opaque handle per client (IdnVoiceClient).
 *   - The configuration and commands as JSON (UTF-8, NUL-terminated); events to the
 *     callback as JSON, valid during the call only.
 *   - Sound: 16-bit mono samples; the speaker at 48 kHz, the microphone at 48 kHz (or
 *     8, 12, 16 or 24 kHz).
 *   - Results: IDN_VOICE_OK (0) or a negative IDN_VOICE_* code.
 *   - Threads: every function may be called from any thread, together, except
 *     idn_voice_close, which must be the handle's last call (nothing else on it under way
 *     or after). idn_voice_pull_speaker_i16 (or _at) is for the audio output thread (it
 *     plays what the library's threads decoded as it came; it never waits for them or the
 *     network). The callback runs on the library's own threads, one event at a time:
 *     hand the JSON to the app's thread, don't block.
 *   - No call unwinds into C (a panic is IDN_VOICE_PANIC, or a null handle).
 *
 * MIT OR Apache-2.0, (c) ADC Industries.
 */
#ifndef IDN_VOICE_CLIENT_H
#define IDN_VOICE_CLIENT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define IDN_VOICE_OK 0
#define IDN_VOICE_BAD_ARGUMENT -1
#define IDN_VOICE_BAD_JSON -2
#define IDN_VOICE_BAD_RATE -3
#define IDN_VOICE_PANIC -4
#define IDN_VOICE_CODEC -5

typedef struct IdnVoiceClient IdnVoiceClient;

/* One event: {"event": "connected"|"reconnecting"|"hello"|"driver"|"joined"|"left"|
 * "talking"|"talk"|"message"|"sos"|"error"|"closed"|"data"|"data_answer"|"other", ...};
 * valid during the call only. "data": {"topic", "payload"}, app data the site's program
 * pushed. "data_answer": see idn_voice_request_data. */
typedef void (*IdnVoiceEventCallback)(void *user_data, const char *event_json);

/*
 * Starts a client; returns at once (it connects in the background: "connected" and
 * "hello" events follow, or "reconnecting" while it can't).
 * config_json: {"credential": "idnv1.<id>.<secret>" (or a program's API key, or a Site
 *                              Manager site token for Voice, "idn1.<...>"),
 *               "link": ["HOST:PORT"], "link_cert_sha256": "3F:1A:...",
 *               "link_server_name": "<32 hex>.site.idn",
 *               "urls": ["https://HOST:29203/voice"], "cert_sha256": "3F:1A:...",
 *               "resume": "<token>", "have": "TALKER:SEQ,...",
 *               "app": "Fleet Driver", "version": "2.4.0",
 *               "transport": "auto"|"quic"|"websocket",
 *               "link_connect_ms": 3000, "link_retry_s": 60, "link_keepalive_ms": 5000,
 *               "ws_connect_ms": 10000, "retry_overlap_ms": 3000, "awake_ms": 1500,
 *               "hold_mic_s": 30, "hold_cmd_s": 30, "hold_message_s": 600,
 *               "hold_sos_s": 3600, "hold_cmds": 100, "fec_loss_pct": 10,
 *               "listen": true, "allow_plain": false,
 *               "link_busy_first_ms": [1000, 5000], "link_busy_then_ms": [2000, 10000],
 *               "link_busy_tries": 5}
 * (the enrolment answer's fields keep their names: pass it with the credential).
 * A command that waited longer than "hold_cmd_s" to be sent ("hold_message_s" for a
 * message, "hold_sos_s" for an SOS; the link down) is dropped, not sent late; past
 * "hold_cmds" waiting the oldest goes, an SOS only when no other is left. Each dropped
 * one comes as {"event": "error", "what": "<its t>", "error": "not sent: ..."}. Joins
 * and leaves are never dropped.
 * The Site Manager's GET /api/v1/voice answer may be passed too, with the credential
 * added: "https" (Voice's HTTPS origin; /voice is added) joins "urls", and "link" may be
 * its object {"port", "addrs", "cert_sha256", "server_name"}. "link_server_name" (or
 * link's "server_name"): the TLS server name sent on QUIC, the site's name (on a port
 * several sites share it picks the site's Voice). "link_busy_*": when QUIC's port,
 * closing a connection as busy, is tried again before QUIC counts as failing. "listen": false for an app that only talks
 * (talkback): sound that comes is let go, the speaker stays silent. Plain http:// or
 * ws:// "urls" to another machine (the credential in the clear) are left out unless
 * "allow_plain": true; loopback ones are kept.
 * callback may be NULL (no events). On a configuration that can't work: NULL, and the
 * callback is called once before this returns with
 * {"event": "error", "what": "config", "error": "..."}; when the client can't start (its
 * threads), the same with "what": "start" (with no callback the reason isn't reported:
 * check the configuration with one while developing).
 */
IdnVoiceClient *idn_voice_connect(const char *config_json, IdnVoiceEventCallback callback,
                                  void *user_data);

/* Any command (docs/VOICE-CLIENT.md §4.3), e.g. {"t": "join", "channel": 3},
 * {"t": "message", "channel": 3, "text": "..."}, {"t": "sos", "position": {"lat", "lon"}},
 * {"t": "answer", "call": 12}. A "talk" works as idn_voice_talk (the microphone follows
 * it; a talk on needs "channel", "user", "all" or "call"; "channel" and "user" together:
 * one driver of a dispatch line, by key). Commands are kept until the
 * server confirms them and sent again after a drop (one sent in the second before a
 * silent drop may arrive twice). IDN_VOICE_BAD_JSON for one that isn't a JSON object
 * with "t", a talk on without a target, "bye" (use idn_voice_close), or "data" (use
 * idn_voice_request_data). A "ping" is
 * ignored (the library pings). */
int32_t idn_voice_send_json(const IdnVoiceClient *client, const char *json);

/* Asks the site's program (app data): payload, a text (UTF-8; at most the site's limit, 16
 * KiB unless it says otherwise), under topic (1 to 64 of A-Z a-z 0-9 . _ / -). The answer
 * comes to the callback, once: {"event": "data_answer", "id", "status", "payload"} (payload
 * null where the program gave none), or {"event": "data_answer", "id", "error", "code"},
 * code "machine_offline" (not connected, or the link lost before the answer), "timeout",
 * "turned_off", "too_large", "too_many", "bad_request" or "not_running" (no program
 * listens). At most once: never held nor sent again. id: the app's own, 1 to 64 bytes, not
 * one still waiting; the program is told it. After "timeout" or a lost link the program may
 * have handled the request: to try again, give the same id. IDN_VOICE_BAD_ARGUMENT for a
 * NULL or a text that isn't UTF-8 (no event then). */
int32_t idn_voice_request_data(const IdnVoiceClient *client, const char *id,
                               const char *topic, const char *payload,
                               uint32_t timeout_ms);

/* Push-to-talk on a channel: on non-zero starts (the microphone is sent from now on),
 * zero stops (channel then unused). The server may end a talk itself ("talk" event,
 * on false: time limit, taken, busy, ...). On "link lost" or "no sound" the library
 * starts the talk again itself (a dead zone): keep recording while the button is held. */
int32_t idn_voice_talk(const IdnVoiceClient *client, uint32_t channel, int32_t on);

/* The microphone: samples mono at rate (any above 0: 8000, 12000, 16000, 24000 and 48000
 * are coded as they come, another such as 44100 converted to 48 kHz first), any count.
 * Coded and sent in frames of the site's length while talking (hello's "frame_ms": 20, or
 * 10 at a "low" or "datagram" latency site; taken at each talk's start), held while the
 * link is down, up to hold_mic_s, and sent after the resume (on a "datagram" site: sent
 * as QUIC datagrams while on QUIC, dropped while the link is down); dropped when not
 * talking. IDN_VOICE_BAD_RATE
 * for a rate of 0, IDN_VOICE_CODEC if the encoder fails. From the recording thread, as
 * samples come. */
int32_t idn_voice_push_mic_i16(const IdnVoiceClient *client, const int16_t *pcm,
                               size_t samples, uint32_t rate);

/* The speaker: fills out with samples mono at 48 kHz, every talker mixed (silence when
 * nobody talks). From the audio output callback. */
int32_t idn_voice_pull_speaker_i16(const IdnVoiceClient *client, int16_t *out,
                                   size_t samples);

/* The same, from an app that knows how long its output holds the sound: output_ms from
 * this call until the first sample is heard (AAudio: from AAudioStream_getTimestamp), at
 * most 10000; 0 or less: not known. It is part of the delay the stats say
 * ("target_ms", "buffered_ms"). Use this one for every pull or for none. */
int32_t idn_voice_pull_speaker_i16_at(const IdnVoiceClient *client, int16_t *out,
                                      size_t samples, float output_ms);

/* The app's output ran empty (an underrun: AAudioStream_getXRunCount went up): from the
 * next pull on each talker is back at its delay at once. Without it that is found out
 * within a second or two. From any thread, the audio output callback too. */
int32_t idn_voice_speaker_fault(const IdnVoiceClient *client);

/* The device's network changed (ConnectivityManager.NetworkCallback): QUIC moves to a
 * fresh socket and goes on (asked at once; with no answer the session is resumed on a new
 * connection); a WebSocket on the old network is resumed on the new one. */
int32_t idn_voice_network_changed(const IdnVoiceClient *client);

/* The app runs again after it was stopped for a while (the screen was off, the app in the
 * background): the link is checked now. The server answers: no event. No answer within
 * "awake_ms": the session is resumed on a new connection at once ("reconnecting",
 * "connected", "hello"). Not connected: tried again at once. */
int32_t idn_voice_awake(const IdnVoiceClient *client);

/* A channel's id by its name (hello's channel list), or -1 (none of that name, no hello
 * yet, or a bad argument). Channels joined (idn_voice_send_json "join") are joined again
 * by the library on a fresh session, before a held talk starts again. */
int64_t idn_voice_channel_id(const IdnVoiceClient *client, const char *name);

/* How the client is doing, as JSON: {"transport": "quic"|"websocket"|null, "talking",
 * "latency": "standard"|"low"|"datagram", "frame_ms", "streams", "packets",
 * "buffered_ms", "target_ms", "mic_held", "mic_dropped", "lost", "stalls", "late",
 * "duplicates", "dropped", "at_most", "speaker_held", "datagrams_out", "datagrams_in"}.
 * "at_most": talkers whose packets come later, again and again, than the most their
 * channel allows for. NULL for a NULL handle.
 * Free with idn_voice_free_string. */
char *idn_voice_stats_json(const IdnVoiceClient *client);

/* The session to come back to after an app restart (within the site's resume_s), as
 * {"resume": "...", "have": "..."}: merge it into the next config_json. NULL while there
 * is no token (none in config_json and no hello yet). Free with idn_voice_free_string. */
char *idn_voice_resume_state(const IdnVoiceClient *client);

/* Signs off ("bye": the session ends now) and frees the handle. No callback comes after
 * it returns. May be called from the callback (it then doesn't wait for the bye). */
void idn_voice_close(IdnVoiceClient *client);

/* Frees a string the library returned. */
void idn_voice_free_string(char *s);

#ifdef __cplusplus
}
#endif

#endif /* IDN_VOICE_CLIENT_H */
