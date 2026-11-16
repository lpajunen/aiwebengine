# Verifying a Webhook Without Holding the Key

```ts
// Slack signs the body. The signing secret never enters JavaScript.
const base = `v0:${timestamp}:${rawBody}`;
if (
  !crypto.hmacVerify({
    secretName: "SLACK_SIGNING_SECRET",
    message: base,
    signature: signatureHeader.replace("v0=", ""),
  })
) {
  return { status: 401, body: "no" };
}
```

The engine asks scripts to verify their own webhook signatures, and it is right
to: Telegram echoes a shared secret in a header, Slack and GitHub sign the
body, and only the sender's documentation says which. `crypto` gives them what
that takes, shaped around the three mistakes webhook verification invites.

## Three mistakes, and what prevents each

**Fetching the secret into JavaScript.** `secretStorage` has no read, on
purpose — `exists()` only says whether a key is there — and keeping a secret in
`scriptStorage` to compare it puts it in the clear, readable by anything holding
`read_storage`.

So the secret is **named, not passed**. `secretEquals` and `hmacVerify` take
the name of a secret and resolve it host-side, exactly as `fetch` resolves
`{{secret:NAME}}` in a header — `user_secrets` first, then the script's own. A
script cannot leak a value it is never given.

The option is `secretName` rather than `secret` for that reason. A field called
`secret` invites somebody to pass one, which would work, and would silently
give up the property they came here for.

**Comparing with `===`**, which leaks the secret a byte at a time to
anyone who can time the endpoint, and looks like working code forever.
`constantTimeEqual` is the primitive; `secretEquals` is it applied to a value
the script never sees. Length is not secret — it is visible in the encoding of
anything that carries one — so a length mismatch answers immediately; what
stays constant is the time taken over two strings of equal length.

**A webhook secret typed by a person.** `randomToken` mints one. It is
refused below 16 bytes and above 64 rather than clamped, because a caller who
asked for 8 and silently got 16 would go on believing it had asked for
something it did not get, and the thing it did not get is the entropy.
(`script_limits.rs` clamps, and is right to: a stored limit takes effect
without a restart and a mistyped one would hold a slot until somebody noticed.
Here the mistake is invisible instead, which is the case for refusing.)

## The surface

| Call                                    | What it answers                          | Capability     |
| --------------------------------------- | ---------------------------------------- | -------------- |
| `crypto.randomUUID()`                   | a v4 UUID, exactly as the web platform's | none           |
| `crypto.randomToken(bytes?, encoding?)` | an unguessable token, 16–64 bytes        | none           |
| `crypto.constantTimeEqual(a, b)`        | equal, without saying where they differ  | none           |
| `crypto.hash(data, options?)`           | the SHA-256 or SHA-512 digest of a token | none           |
| `crypto.secretEquals(name, candidate)`  | does this match the stored secret        | `read_secrets` |
| `crypto.hmacVerify({...})`              | did this key sign these bytes            | `read_secrets` |

The split is the point. Randomness is not authority, and comparing or hashing
strings the caller already holds reveals nothing it did not have — so
model-authored code inside `sandbox.run` may use the first four, and should, because the
alternative is that it writes the comparison itself. The two that resolve a
secret take the gate `fetch` puts on `{{secret:...}}`, and for the same reason:
a narrowed execution that may not reach the account's credentials must not
reach them through a comparison either. `run_js` withholding `read_secrets` is
what stops this becoming an oracle.

## What a refusal means

**A missing secret throws.** Answering `false` would make an unfinished
deployment look exactly like an endpoint under permanent attack — every
delivery refused, the log agreeing, and nothing anywhere naming the key nobody
stored. This is the `{{secret:...}}` rule in the place it matters most: an
unresolvable secret is an error, because behaving as though it resolved is
worse than stopping.

**An unknown algorithm or encoding throws**, naming both what was asked for and
what there is. A verifier silently defaulted from `md5` to `sha256` answers
`false` for every delivery, which reads as an attack rather than as a typo.

**Everything else is `false`.** A signature over different bytes, one of the
wrong length, one that is not valid hex at all — from the script's side these
are one event, _something arrived that this key did not sign_, and
distinguishing them in the return value would put a decoding oracle where a
yes-or-no belongs.

## Algorithms

`sha256` by default, `sha512`, and `sha1`. SHA-1 is here because webhooks still
send it — GitHub's original `X-Hub-Signature` is HMAC-SHA1 — and a verifier
that cannot speak it simply cannot check those deliveries. It is not a choice
to make for something new.

The implementation is pinned against RFC 4231 and RFC 2202 rather than against
its own output, because an HMAC that agrees with itself verifies everything and
protects nothing.

## Storing a token as its digest

A token a script hands out (an API key for an agent, a one-time link) has to be
recognised when it comes back, and a table that keeps it as written is a table
of working credentials for whoever reads it. `crypto.hash` lets the script keep
the digest instead and look a presented token up by it.

That is sound because a token from `randomToken` has at least 128 bits to
guess: nobody recovers it from its digest. It is not sound for a password a
person chose, which a fast digest lets anyone guess offline, so `hash` is not
a password store, and the engine's own accounts do not use it.

`sha256` by default, or `sha512`. `sha1` is refused here: it is in
`hmacVerify` only to check old webhooks, and a digest a script stores is
something new. The input is the string's UTF-8 bytes.

## What is deliberately absent

**Signing.** Verification answers a question about something that arrived;
signing produces a credential. The outbound cases the engine has — a bearer
token, a key in a path — are already served by `{{secret:...}}` without the
script holding anything at all. When an API that wants a signed request turns
up, that is the moment to design it, and the shape it wants will be clearer
then than it is now.

**Stripping the scheme prefix.** GitHub sends `sha256=…` and Slack sends
`v0=…`; the caller strips it. Only the sender's documentation says what the
prefix is, so an engine that guessed would be wrong for the next sender.

## The rule this follows

The engine owns the key, so the script cannot get it wrong. `personalStorage`
is keyed `(script_uri, user_id, key)` by the engine, so a script does not
_fail_ to read another person's data — it cannot name it.
`personalTasks.enqueueFrom` takes a sender rather than an account, so a buggy
webhook can claim the wrong sender and not a different account. This is the
same move: the comparison a solution would have written is one the engine
writes once.

The test for whether something belongs on that list: **can a script get this
wrong in a way that harms someone other than its own author's solution?** A
leaked webhook secret does. A timing side channel does. A guessable token does.

## What the engine still cannot do

Verify that a message came from the sender it names. Telegram's shared secret
proves the _call_ came from Telegram; nothing proves the body was not edited by
whoever holds that secret. Checking the signature is the script's job because
only the script knows the scheme — this gives it the tools, not the judgement.
See `docs/DELEGATION.md` for why that is bounded anyway: a forged delivery
still has to name a sender somebody has linked.
