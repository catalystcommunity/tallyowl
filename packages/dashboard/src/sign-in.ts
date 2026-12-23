// Signing in, and the callback route that finishes it.
//
// `docs/DECISIONS.md` D7: LinkKeys owns human authentication and TallyOwl owns
// the resulting session and authorization. This module never sees a password
// and never verifies an assertion; it begins a login, sends the browser where
// the head said, and hands back what the callback carried.
//
// The session token is kept in `sessionStorage` rather than `localStorage`:
// it ends with the tab. A token that outlived the browser session would sit in
// a shared machine's profile for whoever opens it next.

import {
  fromBeginLoginResponseCbor,
  fromCompleteLoginResponseCbor,
  toBeginLoginRequestCbor,
  toCompleteLoginRequestCbor,
  type CompleteLoginResponse,
} from "./control-api.ts";
import { type Control } from "./transport.ts";

const SESSION_KEY = "tallyowl.session";
const PENDING_KEY = "tallyowl.login";

export interface Storage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

const LOGIN_NAME_KEY = "tallyowl.login.name";

/// The login name a person asked this browser to remember, or "".
///
/// It is kept in `localStorage`, unlike the session: it is not a credential,
/// and its use is that it is still there next week. A browser that refuses
/// storage gets an empty field, not a failure.
export function rememberedLoginName(memory: Storage | undefined): string {
  try {
    return memory?.getItem(LOGIN_NAME_KEY) ?? "";
  } catch {
    return "";
  }
}

/// Keep the login name, or forget it when the person unticked "Remember".
export function rememberLoginName(memory: Storage | undefined, name: string, remember: boolean): void {
  try {
    if (remember && name.length > 0) memory?.setItem(LOGIN_NAME_KEY, name);
    else memory?.removeItem(LOGIN_NAME_KEY);
  } catch {
    // This browser keeps nothing. The person types the name again next time.
  }
}

/// The session this tab holds, if any.
export function heldSession(storage: Storage): string | undefined {
  return storage.getItem(SESSION_KEY) ?? undefined;
}

/// Whether this text has the shape of a TallyOwl session token.
///
/// `tallyowl-head session create` prints one, and it is the only way in for an
/// installation that has no LinkKeys domain. The shape is checked so that a
/// person who pasted an application key, which starts `tow_`, is told so here
/// and not by a refusal that reads like an expired session.
export function isSessionToken(text: string): boolean {
  return /^tos_[0-9a-f]+_\S+$/.test(text.trim());
}

/// Hold a session token an operator issued, for this tab.
export function holdSession(control: Control, storage: Storage, token: string): void {
  const trimmed = token.trim();
  storage.setItem(SESSION_KEY, trimmed);
  control.withSession(trimmed);
}

export function forgetSession(storage: Storage): void {
  storage.removeItem(SESSION_KEY);
  storage.removeItem(PENDING_KEY);
}

/// Where a sign-in sends the browser, and what it posts there.
export interface Departure {
  readonly address: string;
  /// The form fields. Empty means a plain navigation to `address`.
  readonly fields: readonly (readonly [name: string, value: string])[];
}

/// Begin a sign-in and return where to send the browser.
///
/// The callback URL is the installation's configured one, and the head refuses
/// any other. A caller that could choose it could have the token delivered
/// somewhere it picked.
export async function begin(
  control: Control,
  storage: Storage,
  userDomain: string,
  callbackUrl: string,
): Promise<Departure> {
  const payload = await control.call(
    "begin-login",
    toBeginLoginRequestCbor({ userDomain, callbackUrl }),
  );
  const response = fromBeginLoginResponseCbor(payload);
  // The login ID names the pending login and is not a credential: completing
  // it still needs what the callback carried.
  storage.setItem(PENDING_KEY, response.loginId);
  const fields: [string, string][] = [];
  if (response.signedRequest !== undefined) {
    fields.push(["signed_request", response.signedRequest]);
    if (response.username !== undefined) fields.push(["username", response.username]);
  }
  return { address: response.redirectUrl, fields };
}

/// Send the browser to the person's domain.
///
/// The signed request is too large for a URL, so a form posts it. The browser
/// goes with the form, as it does with a link.
export function depart(departure: Departure): void {
  if (departure.fields.length === 0) {
    globalThis.location.assign(departure.address);
    return;
  }
  const form = document.createElement("form");
  form.setAttribute("method", "post");
  form.setAttribute("action", departure.address);
  for (const [name, value] of departure.fields) {
    const input = document.createElement("input");
    input.setAttribute("type", "hidden");
    input.setAttribute("name", name);
    input.setAttribute("value", value);
    form.append(input);
  }
  document.body.append(form);
  form.submit();
}

/// Finish a sign-in from what the callback carried.
///
/// `postedToken` is the token that the head wrote into the document, when the
/// browser arrived with a form `POST`. A LinkKeys server from before the form
/// puts the token in the query of `arrivedUrl`.
///
/// Returns nothing when this is not a callback, so the entry point can call it
/// on every load without deciding first.
export async function complete(
  control: Control,
  storage: Storage,
  arrivedUrl: string,
  postedToken?: string,
): Promise<CompleteLoginResponse | undefined> {
  const encryptedToken = postedToken ?? new URL(arrivedUrl).searchParams.get("encrypted_token");
  const loginId = storage.getItem(PENDING_KEY);
  if (encryptedToken === null || loginId === null) return undefined;

  // Taken rather than read. A completion that fails leaves nothing to try
  // again with a different token, which is the replay protection the SDK says
  // is the application's job.
  storage.removeItem(PENDING_KEY);

  const payload = await control.call(
    "complete-login",
    toCompleteLoginRequestCbor({ loginId, encryptedToken, arrivedUrl }),
  );
  const response = fromCompleteLoginResponseCbor(payload);
  storage.setItem(SESSION_KEY, response.sessionToken);
  control.withSession(response.sessionToken);
  return response;
}
