const UNITS = 4096;

/**
 * The decoder of the Encoding standard. React Native has no `TextDecoder`, or one without `fatal` and `stream`,
 * depending on its version.
 */
export class Utf8 {
  /** Throws at what isn't UTF-8, instead of putting U+FFFD there. */
  readonly #strict: boolean;
  /** The character that is under way: its bits so far, how many bytes are missing, and what the next one may be. */
  #code = 0;
  #missing = 0;
  #low = 0x80;
  #high = 0xbf;
  /** A mark at the very start isn't text. */
  #start = true;

  constructor(strict = false) {
    this.#strict = strict;
  }

  /** `more`: the text goes on in the next piece, maybe in the middle of a character. */
  decode(bytes: Uint8Array, more = false): string {
    // A byte gives two units at most: a U+FFFD for what it breaks off, and its own.
    const units = new Uint16Array(Math.min(bytes.length, UNITS) + 2);
    let text = "";
    let n = 0;
    const put = (code: number) => {
      const mark = this.#start && code === 0xfeff;
      this.#start = false;
      if (mark) return;
      if (code > 0xffff) units[n++] = 0xd7c0 + (code >> 10);
      units[n++] = code > 0xffff ? 0xdc00 + (code & 0x3ff) : code;
    };
    const bad = () => {
      if (this.#strict) throw new Error("not UTF-8");
      this.#expect(0);
      put(0xfffd);
    };
    for (let i = 0; i < bytes.length; i++) {
      if (n >= units.length - 2) {
        text += String.fromCharCode.apply(null, units.subarray(0, n) as unknown as number[]);
        n = 0;
      }
      const byte = bytes[i]!;
      if (this.#missing) {
        if (byte >= this.#low && byte <= this.#high) {
          this.#code = (this.#code << 6) | (byte & 0x3f);
          this.#expect(this.#missing - 1);
          if (!this.#missing) put(this.#code);
          continue;
        }
        bad(); // and this byte begins something new
      }
      if (byte < 0x80) put(byte);
      else if (byte >= 0xc2 && byte <= 0xdf) this.#begin(byte & 0x1f, 1);
      // Not the longer forms of shorter characters, not the halves of a pair, nothing above U+10FFFF.
      else if (byte >= 0xe0 && byte <= 0xef) this.#begin(byte & 0xf, 2, byte === 0xe0 ? 0xa0 : 0x80, byte === 0xed ? 0x9f : 0xbf);
      else if (byte >= 0xf0 && byte <= 0xf4) this.#begin(byte & 0x7, 3, byte === 0xf0 ? 0x90 : 0x80, byte === 0xf4 ? 0x8f : 0xbf);
      else bad();
    }
    if (!more) {
      if (this.#missing) bad();
      this.#start = true;
    }
    return text + String.fromCharCode.apply(null, units.subarray(0, n) as unknown as number[]);
  }

  #begin(code: number, missing: number, low?: number, high?: number): void {
    this.#code = code;
    this.#expect(missing, low, high);
  }

  #expect(missing: number, low = 0x80, high = 0xbf): void {
    this.#missing = missing;
    this.#low = low;
    this.#high = high;
  }
}
