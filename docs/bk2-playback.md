# BK2 playback timing

## Media time comes from the audio device

The player derives media time from the audio device: the instant the timeline
was set (`Clock::anchor`) plus the frames the device has consumed since. When
the device has nothing queued, real time carries media time forward from
wherever the two last agreed. Media time never moves backwards, so a refilled
queue cannot ask the picture for a frame it has already shown.

A clock that is not playing is held. Loading a movie, a paused seek and a
track switch fix the time at the frame on screen (`Clock::hold`), and play
resumes from that value instead of counting the wait. `anchor_clock` is the
only place that sets the timeline, so every path that restarts one fixes the
time explicitly.

Sound is decoded from its own frame cursor and queued 200 ms ahead of the
clock, whatever the picture is doing. A seek, a track switch or a lost device
rebuilds the audio decoder and moves the cursor to the frame the clock
reached. Those three are the only places the queue is cleared, so ordinary
playback neither skips nor repeats a record.

## When the decoder cannot keep up

Packets decode in order, so a dependent frame cannot start before the frames
it needs. A decoder slower than the clip cannot catch up by dropping frames,
and slowing media time down to match it would break audio sync. The player
does three things instead.

A frame that is already 100 ms late when the decoder finishes goes back to the
pool without being converted (`LATE_TOLERANCE`). Decoding it was unavoidable
because later frames need it; converting it is not.

Presentation takes the newest converted frame whose time has come and recycles
the older ones as skipped, so the picture never waits for a frame the clock
has passed.

Once the decoder is 250 ms behind (`RECOVERY_LAG`) it restarts at the next
independent frame from the container index, provided that frame is at most 2 s
ahead (`RECOVERY_SPAN`). The clock and the sound are untouched, and the frames
the restart passed are counted in `Status::skipped`. A longer jump skips more
than holding the picture does, and with no independent frame left there is
nothing to restart from, so in both cases the picture holds and the status
line reports the overload. Media time keeps running, so the movie still ends
when its duration is up.

## Measured

Release build, Windows, RTX 4070 Ti, canvas 960x540, `LFORGE_BK2_OUTPUT` unset.

| file | frames | playback | decode | convert | presented | skipped |
| ---- | ------ | -------- | ------ | ------- | --------- | ------- |
| `rsg_stinger` 3840x2160 | 450 | 15.0 s | 26 to 32 ms | 11 ms | 178 | 235 |
| `show_dest_meet_p2` 1920x1080 | 16015 | 20.0 s sampled | 7.2 ms | 7.3 ms | all | 0 |

The 4K clip ends in 15.0 s from play to `Ended`, with 660,000 audio frames
played and no queue reset. It holds the picture once for 2.3 s: the frames
after keyframe 320 form one dependent run up to the end of the file, so no
restart is available and the player says so instead of inventing one.

The 1080p clip keeps drift between 0.1 and 2.2 ms over 20 s, reports nothing
late or skipped, and pushes 961,920 audio frames while the device plays
951,840 of them. Pause and resume continue from the held time: a pause at
frame 121 resumes at frame 121. A seek while playing and a seek while paused
both re-anchor at the frame on screen and keep audio on the new position.

## Known limits

4K does not reach 30 fps on this machine. The decoder alone needs 26 to 32 ms
per frame against a 33.3 ms budget, so a 4K clip at native frame rate always
skips frames and can hold for a while. The 4K fixture also spends its last
4.3 s in one dependent run, which is where the overload state appears.

Recovery assumes the container's independent-frame flag is right. A frame
marked independent that the decoder cannot start from produces garbage instead
of a clean restart; the corpus runs are what check that assumption.
