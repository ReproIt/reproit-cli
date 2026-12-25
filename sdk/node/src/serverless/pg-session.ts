// Which Postgres calls are session SQL, and which of them later invocations on a warm connection may
// have in their captures too. The second list is short, because a value of one request must never
// reach the capture of another. The proxy has the full rules (crates/proxy/src/session_set.rs).
import type { PgStep } from '../edge/calls.ts';

const SESSION_SQL = /^\s*(?:(?:set|reset|show|discard|deallocate|unlisten)\s|select\s(?!.*\sfrom\s).*(?:set_config|current_setting|version)\s*\()/is;
export const isSession = (sql: string): boolean =>
  sql.split(';').filter((s) => s.trim()).every((s) => SESSION_SQL.test(s));

/** Settings whose values are numbers, switches, and names of the server. `search_path`, `role`, and
 *  `application_name` are not here, because apps set them for each tenant or user. */
const NAMES = 'client_encoding|timezone|datestyle|intervalstyle|extra_float_digits|bytea_output'
  + '|standard_conforming_strings|escape_string_warning|backslash_quote|client_min_messages'
  + '|statement_timeout|lock_timeout|idle_in_transaction_session_timeout|idle_session_timeout'
  + '|transaction_timeout|jit|geqo|synchronous_commit|row_security|work_mem|plan_cache_mode'
  + '|default_transaction_isolation|default_transaction_read_only|default_transaction_deferrable'
  + '|transaction_isolation|transaction_read_only|lc_messages|lc_monetary|lc_numeric|lc_time'
  + '|xmloption|check_function_bodies';
const READ_ONLY = `${NAMES}|server_version|server_version_num|server_encoding`;
const TEXT = String.raw`'[\w ,.:/+-]{0,64}'`;
const VALUE = String.raw`(?:${TEXT}|[\w.+-]{1,64})`;
const MODES = 'isolation|level|read|write|only|committed|uncommitted|repeatable|serializable|not|deferrable';
/** One whole statement. A comment, an alias, a name in quotes, or a parameter matches nothing. */
const SETUP_SQL = new RegExp(String.raw`^\s*(?:${[
  String.raw`set\s+(?:session\s+)?(?:${NAMES})(?:\s*=\s*|\s+to\s+)${VALUE}(?:\s*,\s*${VALUE})*`,
  String.raw`set\s+(?:session\s+)?(?:time\s+zone|names)\s+${VALUE}`,
  String.raw`set\s+session\s+characteristics\s+as\s+transaction(?:\s+(?:${MODES})\b,?)+`,
  String.raw`reset\s+(?:all|${NAMES})`,
  String.raw`discard\s+(?:all|plans|sequences|temp|temporary)`,
  String.raw`deallocate\s+all`,
  String.raw`unlisten\s+\*`,
  String.raw`show\s+(?:${READ_ONLY}|time\s+zone|transaction\s+isolation\s+level)`,
  String.raw`select\s+(?:pg_catalog\.)?(?:version\(\s*\)|current_setting\(\s*'(?:${READ_ONLY})'\s*\)`
    + String.raw`|set_config\(\s*'(?:${NAMES})'\s*,\s*${TEXT}\s*,\s*(?:true|false)\s*\))`,
].join('|')})\s*;?\s*$`, 'i');

/** True when a call can go into the captures of later invocations. In doubt it is false: the call
 *  is then only in the capture of the invocation that sent it. */
export const isSetup = (steps: PgStep[]): boolean =>
  steps.length > 0 && steps.every((s) => !s.params.length && SETUP_SQL.test(s.sql));
