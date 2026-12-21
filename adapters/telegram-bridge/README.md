# Telegram bridge

Lets the owner read one Concierge room, and speak in it, from the Telegram app on their phone.

It is one small program on the owner's computer. It opens no port and runs no server: it asks
Telegram for news and sends messages out.

## What leaves the computer

The text of the room's messages goes to Telegram's servers, and from there to the phone.
Telegram can read it: a bot's chat is not end-to-end encrypted. Keep out of the room anything
that must not leave the computer (for example: no personal names, private data, or accounts). Nothing
else is sent anywhere, and link previews are turned off.

## What it does

- Phone to room. A message in the owner's private chat with the bot is posted to the room as
  the owner's, marked "from your phone". Begin with `@codex` (any agent's label) to speak to one
  agent. Use Telegram's Reply on a message to answer that room message.
- Room to phone. A message that needs the owner, or is addressed to them, is sent whole and
  rings. Every other message is sent as one silent line; `/headlines off` stops those.
- At most 30 one-line messages go out in one pass. The rest are counted and said, `/skipped`
  lists them, and `/full 123` sends message 123 whole.
- The first start begins at the room's newest message: the history is not sent.

## What it promises, and what it does not

- A message from the phone is not lost and not doubled by a stop, as long as it is fetched
  within 24 hours (after that Telegram no longer holds it) and the state file is intact.
- A message to the phone is sent at least once. If a confirmation is lost, that one part can
  arrive twice.
- "From your phone" means: it came through the one bot and the one Telegram account the owner
  set up, on this computer. It does not prove more. Anyone holding the unlocked phone, or the
  Telegram account, speaks as the owner. Any program running as the owner's user on this
  computer could read the bridge's key from the Keychain and do the same.
- So a message from the phone is conversation. It is not approval of an install, a release
  build or a settings change; the agents are told the same.
- If the room is started again or changed underneath, the bridge says so on the phone and
  carries on from the new end; what came between is not sent.

## The owner's steps

Each is the owner's own. An agent must not do them.

1. In Telegram, talk to `@BotFather`, send `/newbot`, and follow it. It gives a token. In the
   same chat send `/setjoingroups` and choose Disable, so the bot cannot be added to a group.
2. Put the token in the Keychain. This asks for it without showing it or keeping it in the
   shell's history:

       security add-generic-password -U -s concierge-telegram-bridge -a bot-token -w

3. Make the bridge's key. This stores it in the Keychain and prints only its fingerprint:

       /usr/bin/python3 <repo>/adapters/telegram-bridge/bridge.py make-key

4. Find your Telegram account's number: send any message to `@userinfobot`. The bot's number
   is the part of the token before the colon.
5. Open the way in (needs a Concierge build that has it):

       concierge-plugin coord telegram-setup --room coord/myproject --bot-id <bot number> --user-id <your number> --key-hash <fingerprint from step 3>

6. In Telegram, open the new bot and press Start.
7. Check, which sends and posts nothing:

       CONCIERGE_BIN=~/.local/bin/concierge-plugin /usr/bin/python3 <repo>/adapters/telegram-bridge/bridge.py check

8. Run it in a terminal (`bridge.py run`, Control-C stops it), or keep it running. A background
   service may not read files under `~/Desktop`, so first put a copy where it may:

       sh <repo>/adapters/telegram-bridge/install.sh
       launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.concierge.telegram-bridge.plist

   `install.sh` copies `bridge.py` to `~/.local/share/concierge/telegram-bridge/` and the
   keep-running file to `~/Library/LaunchAgents/`, and starts nothing. The service uses the
   Concierge program at `~/.local/bin/concierge-plugin`. After `bridge.py` changes, stop the
   service, run `install.sh` again and start it again; until then the old copy keeps running.

## Stopping and undoing

- Stop the kept-running bridge: `launchctl bootout gui/$(id -u)/com.concierge.telegram-bridge`
- Close the way in, so nothing from Telegram is accepted: `concierge-plugin coord telegram-close`
- Take the bot away for good: `/deletebot` in `@BotFather`.
- Remove the secrets: `security delete-generic-password -s concierge-telegram-bridge -a bot-token`
  and the same with `-a bridge-key`.

## When it stops by itself

The bridge stops, and says why in `~/Library/Logs/concierge-telegram-bridge.log`, when the way
in is closed or was set up again, when the token belongs to another bot, or when what it
remembers belongs to another set-up. After setting up again on purpose, run `bridge.py reset`:
it keeps the old state under another name and the next start begins at the room's newest message.

It also stops when the way in is closed or set up again while it runs. It asks at the start of
every round, again after waiting for news, and before each single message or part it sends, so a
long delivery stops part-way. There is no fixed time for this: while it waits for news it does
not ask (up to about 30 seconds), and one request already on its way to Telegram or to the room
when the way in closes is not called back (each may take up to 20 and 60 seconds). A post in
that window is still refused by Concierge itself; one message or part may still reach the phone.

## Files

- `bridge.py`: the program. `run`, `check`, `reset`, `make-key`.
- `test_bridge.py`: its tests. They use stand-ins; they never reach Telegram or the live store.
  With `CONCIERGE_BIN` set, two of them run the real `concierge-plugin` on a store made for the
  test and thrown away.
- `com.concierge.telegram-bridge.plist`: keeps it running. It names this account's home folder.
- `install.sh`: copies the two files above to where a background service may read them.
- State: `~/.local/state/concierge-telegram-bridge/state.json`, readable by the owner only. It
  holds no message text from the room; it holds the text of a phone message only until posted.
