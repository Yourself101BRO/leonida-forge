# BK2 playback timing

## Sound runs on its own thread

The video worker owns the picture. A second thread owns the movie's sound: its
own container index, its own audio decoders, its own cursor and its own output
device. Both read the same spooled file through positional reads on one shared
handle. No lock is held while either side decodes, and a video decode cannot
delay an audio decode.

Transport commands carry a generation id. A seek, a track switch and a stop
answer with the sample the producer actually resumed at and the device frame
count at that instant. The picture anchors its clock on that answer and ignores
an answer for an older generation.

A record holds whatever number of samples the encoder gave it, so record 0
holds 36,480 sample frames and later records hold 1,920. A record's samples are
cumulative on the track timeline, not aligned to the video frame that carries
it. The producer therefore keeps a table of the sample offset of every record,
built from the declared size at the start of each record. A seek maps a media
time to an exact sample, finds the record that contains it, decodes two records
before it for the lapped transform, and trims every sample before the target.
With a stalled picture the sound still decodes, pushes and plays its whole
track, because nothing on the audio path waits for a video decode.

## Media time comes from the audio device

The player derives media time from the device: the instant the timeline was set
plus the frames the device has consumed since. When the queue is empty, real
time carries media time forward from wherever the two last agreed. The clock
does not count a fallback before any sound was queued, and it rejoins the
device once the device count catches up with the real-time reading. Media time
never moves backwards.

A clock that is not playing is held. Loading a movie, a paused seek and a
track switch fix the time at the sample on screen, and play resumes from that
value instead of counting the wait. The seek acknowledgement is the only input
that sets a restart, so the picture and the sound begin from the same sample.

## End of stream

The picture ends when its own frame timeline is over, or when an overload makes
further progress impossible. The transport then waits for the sound: a track
longer than the picture keeps playing until its queue drains, and a track
shorter than the picture does not hold the end back. The wait is bounded at 2 s
and a tail that does not finish is reported, never trimmed. A track whose
declared size is short does not lose its last samples: a seek to the declared
end positions in the last record, and the samples beyond the declaration are
still decoded. A lost device reopens and resumes at the media position the
device had consumed; the samples the queue held at that moment are counted as
lost, never as played or as discarded by a command.

The end-of-run log names every counter with its unit: `decoded_src_frames`,
`pushed_dev_frames`, `played_dev_frames`, `discarded_dev_frames` and
`lost_dev_frames` for the sound, `decoded` and `recovery_skipped` for the
picture. `played + discarded + lost` must equal `pushed`, which the log reports
as `audio_exact`. On the picture side `decoded + recovery_skipped` must reach
the last position the transport held: a frame between zero and that position
that neither counter covers is reported as `unexplained`, and any seek makes
`span_exact` false because the counts no longer describe one continuous pass.
The device's own underrun count is reported apart from the final buffer's
silence padding, `end_underruns`, which counts only after the source was
exhausted, and from the picture's clock fallbacks.

## When the decoder cannot keep up

Packets decode in order, so a dependent frame cannot start before the frames it
needs. A decoder slower than the clip cannot catch up by dropping frames, and
slowing media time down to match it would break audio sync. The player does
three things instead.

A frame that is already 100 ms late when the decoder finishes goes back to the
pool without being converted. Decoding it was unavoidable because later frames
need it. Converting it is not.

Presentation takes the newest converted frame whose time has come and recycles
the older ones as skipped, so the picture never waits for a frame the clock has
passed.

Once the decoder is 250 ms behind it restarts at the next independent frame
from the container index, provided that frame is at most 2 s ahead. The clock
and the sound are not touched, and the frames the restart passed are counted as
skipped. A longer jump skips more than holding the picture does, and with no
independent frame left there is nothing to restart from, so in both cases the
picture holds and the status line reports the overload. Media time keeps
running, so the movie still ends when its duration is up.

The conversion pool is bounded twice: by a frame count, `queue + workers + 1`
and at least six, and by a byte budget of 1 GiB. A frame costs its decoded
planes and its converted buffer, four bytes a pixel each, so a 4K frame kept at
native size costs 66,355,200 bytes and the pool holds nine of them. A single
frame larger than a third of the budget is refused when the movie is opened, so
the three frames a decode, a conversion and a presentation need at once always
fit. This is a bound on the pool, not on the process: the container index, the
decoder's own state, the audio producer and its device queue, the spool file on
disk, and the one image the window holds after an upload are all outside it.

A run that ends because the window closed logs the same ledger: queued and
finished work is purged and counted, and frames a worker was still converting
are counted as held, so the decoded total still adds up.

## Acceptance seams

Three environment variables exist so an acceptance run can exercise paths that
hardware cannot be asked for. Each is read once, when a movie opens or when the
sound thread starts, and each is off unless it is set to a positive number:

- `LFORGE_BK2_STALL_MS` sleeps that many milliseconds before every video decode,
  which is how the audio lead is measured against a stalled decoder.
- `LFORGE_BK2_DEVICE_LOSS_MS` forces the device error path that many
  milliseconds after playback starts: the stream is dropped, reopened, and the
  producer resumes at the media position the device had consumed.
- `LFORGE_BK2_OUTPUT` fixes the output size to `original` or to a pixel bound,
  so a measurement is not taken at whatever size the window happens to be.

Nothing else selects them: there is no window control, setting or command line
flag, and an unset or unparsable value means normal playback.

## Known limits

4K does not reach 30 fps on this machine. The decoder alone needs 28 to 40 ms
per frame against a 33.3 ms budget, so a 4K clip at native frame rate skips
frames and holds the picture while the sound keeps playing. The cost is in the
decoder's transform and entropy work, not in allocation or conversion, so the
picture path is not what limits it.

Recovery assumes the container's independent-frame flag is right. A frame
marked independent that the decoder cannot start from produces garbage instead
of a clean restart. The corpus runs are what check that assumption.
