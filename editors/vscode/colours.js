// One highlighted document's semantic tokens: dxlint's own, joined by other
// servers' when they have answered. Each side is asked once per document
// version; theirs are never waited for, and a late answer asks the editor
// to fetch again once (fetching again finds both answers kept).
const { merge } = require("./tokens");

class DocumentColours {
  // `ours(version)`: dxlint's token data; `theirs(version)`: other servers'
  // absolute tokens in dxlint's legend; `refresh()`: the editor should ask again.
  constructor({ ours, theirs, refresh }) {
    this.askOurs = ours;
    this.askTheirs = theirs;
    this.refresh = refresh;
    this.oursAsked = undefined;
    this.theirsAsked = undefined;
  }

  // dxlint's own token data for `version`.
  ours(version) {
    if (this.oursAsked?.version !== version) {
      const asked = { version, data: this.askOurs(version) };
      // A failed ask (the server restarting) is asked again next time.
      asked.data.catch(() => {
        if (this.oursAsked === asked) this.oursAsked = undefined;
      });
      this.oursAsked = asked;
    }
    return this.oursAsked.data;
  }

  theirs(version) {
    if (this.theirsAsked?.version !== version) {
      const asked = { version, settled: false, late: false, tokens: [] };
      this.askTheirs(version).then((tokens) => {
        asked.tokens = tokens ?? [];
      }, () => {}).finally(() => {
        asked.settled = true;
        if (asked.late && asked.tokens.length && this.theirsAsked === asked) this.refresh();
      });
      this.theirsAsked = asked;
    }
    return this.theirsAsked;
  }

  // The token data to show for `version`.
  async tokens(version) {
    const theirs = this.theirs(version);
    const ours = await this.ours(version);
    if (theirs.settled) {
      return merge(ours, theirs.tokens);
    }
    theirs.late = true;
    return ours;
  }
}

module.exports = { DocumentColours };
