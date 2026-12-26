// The library's one error type: every promise it rejects because of the server, the link or
// the browser rejects with it, so `instanceof VoiceError` and `code` work for all.

/** An error of the client, with a short `code`. */
export class VoiceError extends Error {
  constructor(message, code, extra) {
    super(message);
    this.name = 'VoiceError';
    this.code = code;
    if (extra) Object.assign(this, extra);
  }
}
