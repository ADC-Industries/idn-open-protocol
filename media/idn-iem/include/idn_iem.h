/*
 * idn_iem.h: the C ABI of IDN's phone mixing library (crate idn-iem, src/ffi.rs;
 * spec/extensions/idn-iem.md §I.8). Written by hand to match src/ffi.rs.
 *
 * A musician's phone takes a desk's IEM flow, mixes it by the musician's mix (followed
 * live from the desk) and plays it. Talkback goes through the site's IDN Voice server
 * (built with feature "talkback", on by default): the phone talks in a talkback channel
 * that only the desk hears.
 *
 *   - One opaque handle per desk connection (IdnIemReceiver), and one per talkback
 *     session (IdnIemTalkback).
 *   - Structured data as JSON (UTF-8, NUL-terminated); strings the library returns are
 *     freed with idn_iem_string_free.
 *   - Results: IDN_IEM_OK (0) or a negative IDN_IEM_* code.
 *   - Every function may be called from any thread. idn_iem_render is for the audio
 *     thread: it decodes there and never waits for the network.
 *   - Except idn_iem_free: not while any other call on the same handle is under way
 *     (idn_iem_render included: stop the audio output first), and not from inside an
 *     event callback.
 *   - No call unwinds into C (a panic is IDN_IEM_PANIC).
 *
 * MIT OR Apache-2.0, (c) ADC Industries.
 */
#ifndef IDN_IEM_H
#define IDN_IEM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define IDN_IEM_OK 0
#define IDN_IEM_BAD_ARGUMENT -1
#define IDN_IEM_IO -2
#define IDN_IEM_TLS -3
#define IDN_IEM_HTTP -4
#define IDN_IEM_TOKEN_NEEDED -5
#define IDN_IEM_TOKEN_REFUSED -6
#define IDN_IEM_FULL -7
#define IDN_IEM_BUSY -8
#define IDN_IEM_NOT_ALLOWED -9
#define IDN_IEM_BAD -10
#define IDN_IEM_NO_FLOW -11
#define IDN_IEM_NO_MULTICAST -12
#define IDN_IEM_NO_MIX -13
#define IDN_IEM_UNKNOWN_CHANNEL -14
#define IDN_IEM_TIMEOUT -15
#define IDN_IEM_DESK -16
#define IDN_IEM_CONFIG -17
#define IDN_IEM_CLOSED -18
#define IDN_IEM_PANIC -19
#define IDN_IEM_UNSUPPORTED -20

typedef struct IdnIemReceiver IdnIemReceiver;

/* Events: one JSON object a call, valid during the call only. */
typedef void (*IdnIemEventCallback)(void *user, const char *json);

/*
 * Connects (blocks up to connect_timeout_ms in all, 5 s by default).
 * config_json: {"desk": "HOST[:PORT]", "token": "idn1...", "mix": "drums",
 *               "transport": "auto"|"unicast"|"multicast",
 *               "buffer_ms": 15,
 *               "net_wait": "auto"|"ceiling"|"fixed", "net_wait_ms": 95,
 *               "net_safety_pct": 5,
 *               "multicast_wait_ms": 1500, "multicast_interface": "192.168.1.30",
 *               "udp_port": 29224, "connect_timeout_ms": 5000,
 *               "ca_sha256": "AB:CD:...", "machine": "ab12...", "plain": false}
 * ca_der/ca_len: a certificate to pin over HTTPS (the desk's own or the site CA's, DER);
 * NULL with no "ca_sha256": plain HTTP, to the desk's own machine only; another address is
 * refused (IDN_IEM_CONFIG) unless "plain" is true. UNSAFE: the token and the session's keys
 * then cross the network in clear. For a network of your own under test, or a tunnel that
 * encrypts.
 * "machine", with the site CA pinned: the fingerprint of the desk's machine as the site
 * lists it. Give it: without it any machine of the site can answer in the desk's place, and
 * is sent the token.
 * On failure: NULL; *err_code and err (when not NULL) say why.
 */
IdnIemReceiver *idn_iem_connect(const char *config_json, const uint8_t *ca_der,
                                size_t ca_len, int32_t *err_code, char *err,
                                size_t err_len);

/* Ends the session (BYE) and frees the handle, waiting for the library's threads (not the
   push channel's, which may be in a connect to a desk gone away: it ends by itself, and
   no event callback comes after this returns). Not to
   be called while any other call on the same handle is under way on another thread
   (idn_iem_render included: stop the audio output first), nor from inside an event
   callback (if it is all the same, the callback's thread is let go rather than waited
   for; the callback must not use the handle after). */
void idn_iem_free(IdnIemReceiver *h);

/* The mix: `frames` frames of stereo interleaved float, 48 kHz, into out[2 * frames]. */
int32_t idn_iem_render(const IdnIemReceiver *h, float *out, size_t frames);

/* The musician's controls (ch: the desk channel's number; a pair by either side). */
int32_t idn_iem_set_level(const IdnIemReceiver *h, uint16_t ch, float db);   /* -144..+10 */
int32_t idn_iem_set_pan(const IdnIemReceiver *h, uint16_t ch, float pan);    /* -1..+1 */
int32_t idn_iem_set_mute(const IdnIemReceiver *h, uint16_t ch, int32_t on);
int32_t idn_iem_set_solo(const IdnIemReceiver *h, uint16_t ch, int32_t on);
int32_t idn_iem_set_in_mix(const IdnIemReceiver *h, uint16_t ch, int32_t on);
int32_t idn_iem_set_master(const IdnIemReceiver *h, float db);

/* JSON (free with idn_iem_string_free; NULL on a bad handle). */
char *idn_iem_mix_json(const IdnIemReceiver *h);      /* {"id","name","master_db","channels":{...}} or null */
char *idn_iem_mixes_json(const IdnIemReceiver *h);    /* [{"id","name"}]: the mixes it may play */
char *idn_iem_channels_json(const IdnIemReceiver *h); /* [{"id","name","color","pair","side"}] */
char *idn_iem_status_json(const IdnIemReceiver *h);   /* {"connected","transport","buffer_ms","net_ms","net_learned_ms","brief_ms","dead_moments","longest_dead_ms","loss_pct","latency_ms",
                                                         "clock":"measured"|"estimated"|"not_believed"|"","clock_off_ms","way_or_clock_ms",...} */

/* Meters: the desk's level of each flow channel (after its processing, before its fader),
   sent over the push channel at the desk's iem_meter_hz while on (on: non-zero), and this
   phone's own mix as it plays (falling to -144 when idn_iem_render isn't called for more
   than 300 ms). JSON: {"on","seq","age_ms","channels":{"<id>":[peak_db,rms_db]},
   "output":[[peak_db,rms_db] left, right],"refused"} (free with idn_iem_string_free).
   "refused": null, or why the desk refused them ("on" is then false; asked again after
   a reconnect, idn_iem_set_token or idn_iem_set_meters(h, 1)). */
int32_t idn_iem_set_meters(const IdnIemReceiver *h, int32_t on);
char *idn_iem_meters_json(const IdnIemReceiver *h);

/* The next event, waiting up to timeout_ms; NULL for none. Every event with its fields:
   README.md, "Events". */
char *idn_iem_next_event(const IdnIemReceiver *h, uint32_t timeout_ms);
/* Events to cb instead, on the library's threads, mostly the one that takes the sound off
   the network: keep it short and never block in it (hand the event to a thread of the
   app's), or the sound that comes meanwhile is late. NULL: back to the queue. On return the
   callback replaced is no longer running and won't be called again (calls in flight on
   other threads are waited for), so its user pointer may be freed; called from within an
   event callback it doesn't wait (the old one may still run on another thread). */
int32_t idn_iem_set_event_callback(const IdnIemReceiver *h, IdnIemEventCallback cb,
                                   void *user);

/* The app's sound output latency (ms): how long after a call what idn_iem_render fills is
   heard. Said before the first call, and again when it changes; counted in the status's
   latency_ms. */
int32_t idn_iem_set_output_latency_ms(const IdnIemReceiver *h, float ms);
/* A new token (before the old one expires). */
int32_t idn_iem_set_token(const IdnIemReceiver *h, const char *token);
/* Plays another of the mixes it may play (idn_iem_mixes_json) without reconnecting; the
   mix played stays on IDN_IEM_NO_MIX. */
int32_t idn_iem_set_mix(const IdnIemReceiver *h, const char *id);
/* 0 auto, 1 unicast, 2 multicast. */
int32_t idn_iem_set_transport(const IdnIemReceiver *h, int32_t transport);

/* The library's own sound output (built with feature "play"; else IDN_IEM_UNSUPPORTED).
   One that doesn't start, or is lost while it plays, is said with its reason: an event
   {"type": "error", "error": "output", "message"} and the status's "error". Lost, start it
   again (not from inside the event callback). */
int32_t idn_iem_play_start(const IdnIemReceiver *h, const char *device);
int32_t idn_iem_play_stop(const IdnIemReceiver *h);

/*
 * Talkback through IDN Voice (feature "talkback"). Returns at once; the session starts
 * in the background.
 * config_json: {"voice": {the Site Manager's GET /api/v1/voice answer: "urls", "https",
 *               "cert_sha256", "link": {"port", "addrs", "cert_sha256", "server_name"},
 *               "latency", "talkback": [names]},
 *               "token": "idn1..." (POST /api/v1/token, {"aud": {"engine": "app:voice"}, "scope": "read"} or "control"),
 *               "channel": "Band talkback" (left out: the site's only talkback channel),
 *               "password": "..." (a password channel's; else left out),
 *               "app": "...", "version": "..."}
 * Events to cb (may be NULL) on the library's thread: {"type": "connected", "transport"},
 * {"type": "ready", "channel", "may_talk"}, {"type": "talking", "on", "why"},
 * {"type": "refused", "reason"}, {"type": "lost", "reason"} (connecting again),
 * {"type": "closed", "reason"} (for good: a fresh token and handle needed),
 * {"type": "error", "message"}.
 * On failure: NULL; *err_code and err (when not NULL) say why.
 */
typedef struct IdnIemTalkback IdnIemTalkback;
IdnIemTalkback *idn_iem_talkback_connect(const char *config_json, IdnIemEventCallback cb,
                                         void *user, int32_t *err_code, char *err,
                                         size_t err_len);
/* Push-to-talk pressed (IDN_IEM_NOT_ALLOWED: this user may not talk there;
   IDN_IEM_CLOSED: the session ended), the microphone (any rate, interleaved channels;
   ignored while not talking), released. */
int32_t idn_iem_talkback_start(const IdnIemTalkback *h);
int32_t idn_iem_talkback_feed(const IdnIemTalkback *h, const float *pcm, size_t frames,
                              uint32_t rate, uint16_t channels);
int32_t idn_iem_talkback_stop(const IdnIemTalkback *h);
/* {"connected","transport","channel","channel_id","joined","may_talk","held","talking",
   "latency","frame_ms","mic_held","mic_dropped","closed","error"}
   (free with idn_iem_string_free). */
char *idn_iem_talkback_status_json(const IdnIemTalkback *h);
/* Signs off and frees the handle; no event comes after it returns. */
void idn_iem_talkback_free(IdnIemTalkback *h);

void idn_iem_string_free(char *s);
/* Static; not freed. */
const char *idn_iem_version(void);

#ifdef __cplusplus
}
#endif

#endif /* IDN_IEM_H */
