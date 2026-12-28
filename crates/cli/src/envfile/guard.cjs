// `reproit` loads this into Node for a replay. A read of `.env` or `.env.*` returns the replay
// values for the variables that replay controls, so that a loader cannot set a live server.
'use strict';

(() => {
  const fs = require('node:fs');
  const path = require('node:path');
  const values = JSON.parse(process.env.REPROIT_ENV_GUARD || '{}');

  // The start of an assignment, then its value. A quoted value can span lines, and a match
  // takes it whole, so a line inside it is not read as an assignment.
  const assignment = new RegExp(
    [
      String.raw`^((?:\uFEFF|\xEF\xBB\xBF)?[ \t]*(?:export[ \t]+)?`,
      String.raw`([\w.-]+)[ \t]*(?:=|:(?=[ \t]))[ \t]*)`,
      String.raw`("(?:\\[\s\S]|[^"\\])*"|'(?:\\[\s\S]|[^'\\])*'|`,
      '`(?:\\\\[\\s\\S]|[^`\\\\])*`',
      String.raw`|[^\r\n]*)`,
    ].join(''),
    'gm',
  );

  const quoted = (value) => {
    const mark = ["'", '"', '`'].find((quote) => !value.includes(quote)) ?? '';
    return `${mark}${value}${mark}`;
  };
  const replace = (text, encode) =>
    text.replace(assignment, (line, start, name) =>
      Object.hasOwn(values, name) ? start + encode(quoted(values[name])) : line,
    );
  // Latin-1 keeps each byte of the file as it is.
  const bytes = (value) => Buffer.from(value, 'utf8').toString('latin1');
  const rewrite = (data) =>
    typeof data === 'string'
      ? replace(data, (value) => value)
      : Buffer.from(replace(data.toString('latin1'), bytes), 'latin1');

  const isEnvFile = (file) => {
    const named = typeof file === 'string' || Buffer.isBuffer(file) || file instanceof URL;
    if (!named) return false;
    const name = path.basename(file instanceof URL ? file.pathname : String(file));
    return name === '.env' || name.startsWith('.env.');
  };

  const { readFileSync, readFile } = fs;
  const readPromise = fs.promises.readFile;
  fs.readFileSync = function (file, ...rest) {
    const data = readFileSync.call(this, file, ...rest);
    return isEnvFile(file) ? rewrite(data) : data;
  };
  fs.readFile = function (file, ...rest) {
    const done = rest.at(-1);
    if (isEnvFile(file) && typeof done === 'function') {
      rest[rest.length - 1] = (err, data) => done(err, err ? data : rewrite(data));
    }
    return readFile.call(this, file, ...rest);
  };
  fs.promises.readFile = function (file, ...rest) {
    const read = readPromise.call(this, file, ...rest);
    return isEnvFile(file) ? read.then(rewrite) : read;
  };
  // ES modules that import these by name get the new functions too.
  require('node:module').syncBuiltinESMExports();
})();
