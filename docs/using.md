# Using it

What you can say, and what the reminders, grocery lists and calendar do. Setting it up is in
the [README](../README.md) and [server.md](server.md).

## Contents

* [What you can say](#what-you-can-say)
* [Reminders](#reminders)
* [Grocery lists](#grocery-lists)
* [Calendar](#calendar)

## What you can say

The same in the REPL and the apps.

| Say | Result |
|---|---|
| `remind me tomorrow morning to call the dentist` | task due tomorrow 09:00 |
| `remind me to water the plants` | due today at 18:00, or tomorrow from 16:00 on (`default_due`) |
| `remind me to water the plants someday` | undated task |
| `what do I have tomorrow?` · `what's on my list?` | lists tasks |
| `what's left today?` | what's still to come, what's overdue, what's finished |
| `what do I have next week?` | the week, by type |
| `what house stuff do I have?` · `the filter is work` | lists or changes a type |
| `move the dentist to friday 3pm` · `snooze it for 2 hours` | reschedules |
| `I called the dentist` | marks it done (matched by meaning) |
| `delete the milk task` | deletes it |
| `remind me every wednesday at 6pm to roll the trash cans down` | repeating task |
| `every day at 9pm` · `on weekdays` · `every other saturday` · `on the 1st of every month` | other repeats |
| `skip the trash this week` | skips one occurrence |
| `stop repeating the trash` | makes it a one-off |

Every task gets a type: health, house, work, events or other. The model picks
it; the reply names it, and you can change it by saying so, in the app or in the
calendar.

If the task the model picked doesn't match your words, it asks first ("Did you
mean #3 Walk Jax?"). Deleting a repeating task always asks, and "skip" removes
just the current occurrence. Done or skipped repeats move to their next time;
if one is still open when the next arrives, it counts as missed.

If a time could mean two things, it asks before doing anything: "next friday"
while this week's is still ahead, today's own name ("friday" on a Friday),
"today" once 09:00 has passed, "at 9" when 9am is over. Answer in words ("the
first one", "tonight", "jan 9 at 3pm"), tap an answer in the app, or say "no".
Anything else counts as a new request, and the question is dropped.

REPL commands: `/list`, `/all`, `/status`, `/help`, `/quit`. `repl -e "..."`
sends one request; `--server URL` points at another machine.

## Reminders

From the due time until done or moved, getting snarkier. Timing is in
`todo.toml`: the REPL prints every minute; the phone and watch
are notified at 0, 10, 30 and 60 minutes, then every 3 hours, silent 22:00–08:00.
Done on one clears the notification on the other. So does swiping it away, but
that doesn't finish the task, and the next reminder still comes.

Events (appointments, dinners, meetings) are also announced a day and an hour
ahead (`[alerts.events]`).

Every morning at 07:30 they also get the day's tasks by type and what's overdue
(`summary_at`), and on Sundays at 18:00 the coming week (`week_summary_at`).
`""` turns either off.

## Grocery lists

A note from Apple Notes becomes a checklist in the iPhone app, sorted for a walk through
the store:

1. In the note, tap Share, then Thunderhead (perhaps under More).
2. Notes asks you to confirm that you are sharing **a copy of the note**. That is what's
   wanted: Thunderhead only gets the text. The note, and who it is shared with, stay as
   they are.
3. Thunderhead opens and asks what to do with the note. Tap **Sort grocery list**.
4. The list comes by aisle, under the store's name and address. Tap things
   as you find them; that works without a signal, and doesn't check them off in the note.

A copy doesn't follow the note. If someone adds to it, share it again: what you checked
off in the last 12 hours stays checked. Press and hold an item to say where it really is,
or to have it looked up again. The cart button shows all your lists, where you can also
paste a new one.

Tap the store's name to choose another Kroger store on a map. The list is sorted again for
it, and so are later ones. This needs [Kroger set up](server.md#grocery-aisles).

Aisles need a free Kroger account ([server.md](server.md#grocery-aisles)); without
one, the list is sorted by department.

## Calendar

Month, week, day and agenda views, today's remaining tasks, search, and
reminders for anything overdue. Changes made anywhere else show up at once.
The sky follows your overdue count, from clear (0) to a storm (10 or more).

Drag a task to move it, click it to edit, tick it when it's done, or add one
with **New task**. On a phone, press and hold to drag, and swipe to change
period. Moving a repeating task asks whether you mean this one or the series.
Most changes offer Undo; deleting doesn't.

Keys: `m` `w` `d` `a` views, `←` `→` move, `t` today, `n` new, `/` search.
Dismissing or snoozing a reminder affects only that browser, not the apps. Add
`?static` to the address to turn the animations off.

There is no login, so **editing is on only when the calendar is limited to
your own machine**, as it is when run locally. On a deployed server, which is
open to your network, it's read-only. To allow edits there too (anyone on the
network could then change or delete tasks), set `allow_edits = true` under
`[calendar]` in `/etc/todo-agent/todo.local.toml`, let the service write with
`sudo systemctl edit calendar`:

```ini
[Service]
ReadWritePaths=/var/lib/todo-agent
```

and run `sudo systemctl restart calendar`.
