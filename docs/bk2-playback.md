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
With a 400 ms stall injected into every video decode the 15 s 4K clip still
decodes, pushes and plays exactly 720,000 sample frames, with no device
underrun and no clock fallback.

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
still decoded. The 533 s fixture declares 25,624,000 frames and decodes
25,624,320. The extra 320 are the real tail and match the sequential PCM.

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
native size costs 66,355,200 bytes and the pool holds nine of them. One frame
larger than 512 MiB is refused when the movie is opened instead of being
multiplied by the frame count.

## Measured

Release build, Windows, RTX 4070 Ti, canvas 960x540.

| file | frames | playback | decode | convert | presented | skipped |
| ---- | ------ | -------- | ------ | ------- | --------- | ------- |
| `rsg_stinger` 3840x2160 | 450 | 15.0 s | 32 to 40 ms | 11 ms | 226 | 224 |
| `show_dest_meet_p2` 1920x1080 | 16015 | 20.0 s sampled | 6.7 ms | 7.0 ms | all | 0 |

The 4K clip plays 450 frames in 15.0 s with no stall injected. Its decoder is
slower than the 33.3 ms frame period, so it presents about 15 frames per second
and recovers at independent frames. With 400 ms injected into every decode and
a 100 ms conversion, the sound still decodes, pushes and plays 720,000 frames
with no device underrun; only the picture falls behind.

A simulated device loss at 12 s into a 30 s clip reopens the device and
repositions the producer at the media position the device had consumed. The run
ends with 900 of 900 frames decoded and shown, 1,453,440 frames decoded and
pushed, 1,440,000 played, the 13,440 the queue held at the loss counted as
lost, nothing unaccounted and no device underrun.

The 1080p clip keeps drift at 3.3 ms over 20 s, reports nothing late or skipped,
and pushes 963,840 audio frames while the device plays 951,840 of them.

## Known limits

4K does not reach 30 fps on this machine. The decoder alone needs 28 to 40 ms
per frame against a 33.3 ms budget, so a 4K clip at native frame rate skips
frames and can hold for a while. A Linux gprof build of the pinned decoder puts
24.5% of decode time in `bink2f_idct_add`, 13.7% in `bink2g_idct`, 11.5% in
`bink2_get_block_flags` and 7.7% in `bink2g_decode_ac`, so the cost is transform
and entropy work, not allocation. An `-O3 -flto` build is 1.8% faster than
`-O2` and decodes identical planes. A SIMD YUV conversion library converts 4K
to BGRA in 6.5 ms against 9.1 ms for the product converter, but converting at
native size and then resizing to 960x540 costs 23 ms against 3.6 ms for the
fused product scaler, so it is not adopted.

Recovery assumes the container's independent-frame flag is right. A frame
marked independent that the decoder cannot start from produces garbage instead
of a clean restart. The corpus runs are what check that assumption.
