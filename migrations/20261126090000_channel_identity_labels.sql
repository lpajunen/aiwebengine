-- What a person sees for a linked sender, when its identity means nothing to
-- them.
--
-- A Telegram id is a number its owner recognises from their own chat. A
-- sender that authenticates with a bearer token (`registerRoute`'s `sender`)
-- is identified by the token's digest, and sixty-four hex characters on the
-- consent page or the account page tell the person nothing about what they
-- are linking or unlinking. The script names it instead — "Backup monitor" —
-- when it mints the invitation, and the label travels with the invitation
-- into the link.
--
-- Display only. Nothing resolves or authorizes by it, so it is never
-- compared and may repeat.
ALTER TABLE script_channel_link_tokens ADD COLUMN IF NOT EXISTS label TEXT;
ALTER TABLE script_channel_identities ADD COLUMN IF NOT EXISTS label TEXT;
