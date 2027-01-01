# References

Why ClearClip works the way it does, and where each fact comes from. "Measured" means it was tested on
the development PC: Windows 11, i7-12700 (8 P + 4 E cores), RTX 3070, FFmpeg N-127043.

## CPU: E-cores and EcoQoS (`src/daemon/affinity.rs`)

| # | Decision | Source |
|---|---|---|
| 1 | E-cores are the lowest `EfficiencyClass`; higher values are "faster but less power-efficient" | [SYSTEM_CPU_SET_INFORMATION](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-system_cpu_set_information) |
| 2 | CPU Sets are a *soft* affinity that cooperates with power management | [CPU Sets](https://learn.microsoft.com/en-us/windows/win32/procthread/cpu-sets), [SetProcessDefaultCpuSets](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-setprocessdefaultcpusets) |
| 3 | A hard affinity mask is set as well. It wins over CPU Sets and child processes inherit it, so the window resets it | [SetProcessAffinityMask](https://learn.microsoft.com/windows/win32/api/winbase/nf-winbase-setprocessaffinitymask) |
| 4 | EcoQoS for housekeeping threads only | [Quality of Service](https://learn.microsoft.com/en-us/windows/win32/procthread/quality-of-service), [SetThreadInformation](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-setthreadinformation), [Introducing EcoQoS](https://devblogs.microsoft.com/performance-diagnostics/introducing-ecoqos/) |

Measured: with CPU Sets alone, 93 % of capture wake-ups ran on P-cores while Windows had the E-cores
parked. With the mask it is 0 %.

## Screen capture (`src/daemon/native_capture.rs`)

- `LastPresentTime == 0` means only the pointer changed: [DXGI_OUTDUPL_FRAME_INFO](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/ns-dxgi1_2-dxgi_outdupl_frame_info)
- Release a frame just before acquiring the next one: [ReleaseFrame](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-releaseframe)
- When `ACCESS_LOST` happens: [AcquireNextFrame](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-acquirenextframe)
- `E_ACCESSDENIED` on the secure desktop, and the limit of four duplicating apps: [DuplicateOutput](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput)
- Rotation and drawing the pointer: [Desktop Duplication API](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/desktop-dup-api)

## Game window (`src/daemon/window_capture.rs`, `src/daemon/game.rs`)

- Capturing one window, even while others cover it: [Screen capture](https://learn.microsoft.com/en-us/windows/uwp/audio-video-camera/screen-capture), [IGraphicsCaptureItemInterop](https://learn.microsoft.com/en-us/windows/win32/api/windows.graphics.capture.interop/nf-windows-graphics-capture-interop-igraphicscaptureiteminterop-createforwindow)
- No yellow border, pointer on or off, frame interval: [GraphicsCaptureSession](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession)
- The frame interval has to be set for more than about 50 fps on Windows 11 24H2: [Win32CaptureSample #82](https://github.com/robmikh/Win32CaptureSample/issues/82)

Not documented: Windows keeps its own list of games under `HKCU\System\GameConfigStore`. It was observed on
the development PC, where it also contained Discord, so a list of known non-games has priority over it.
Games in exclusive full screen cannot be captured as a window. They are read from the screen, but only
while they are in front.

## Hardware encoder (`src/daemon/native_capture.rs`)

- Event model, unlocking and shutdown: [Asynchronous MFTs](https://learn.microsoft.com/en-us/windows/win32/medfound/asynchronous-mfts), [IMFShutdown](https://learn.microsoft.com/en-us/windows/win32/api/mfidl/nn-mfidl-imfshutdown)
- Output type before input type, and the supported properties: [H.264 Video Encoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder)
- Picking the encoder on the GPU that owns the monitor: [MFTEnum2](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mftenum2)
- SPS/PPS in Annex B form: [MF_MT_MPEG_SEQUENCE_HEADER](https://learn.microsoft.com/en-us/windows/win32/medfound/mf-mt-mpeg-sequence-header-attribute)
- `MFShutdown` may block for a few seconds: [MFLockPlatform](https://learn.microsoft.com/windows/win32/api/mfapi/nf-mfapi-mflockplatform)

Measured, not documented anywhere we found: NVIDIA's `nvEncMFTH264x.dll` can run a callback after
`Shutdown`. Releasing the encoder at once crashed 10 of 42 teardowns; releasing it two seconds later
crashed none of 348. Stopping with a frame still in flight sometimes blocks for 5 s in the driver
(4 of 126); waiting for that frame first did not (0 of 66).

## Audio (`src/daemon/audio.rs`)

- Event-driven loopback works since Windows 10 1703: [Loopback Recording](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording)
- Loopback delivers nothing while the PC is silent, so the mixer fills gaps by timestamp: [GStreamer !1588](https://gitlab.freedesktop.org/gstreamer/gst-plugins-bad/-/merge_requests/1588)
- The QPC position is already in 100 ns units: [IAudioCaptureClient::GetBuffer](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiocaptureclient-getbuffer)
- Allowed AAC bitrates (96, 128, 160, 192 kbps) and sample rates: [AAC Encoder](https://learn.microsoft.com/en-us/windows/win32/medfound/aac-encoder)

- Listening to one app and its child processes, since build 20348: [AUDIOCLIENT_ACTIVATION_PARAMS](https://learn.microsoft.com/en-us/windows/win32/api/audioclientactivationparams/ns-audioclientactivationparams-audioclient_activation_params), [ApplicationLoopback sample](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/)

Measured: the encoder's timestamps already include its priming delay. A click lands on the exact sample.

Measured: when listening to one app, Windows keeps three packets of 10 ms, whatever buffer size is asked
for, and drops the rest silently. Looking every 30 ms lost 15 of 1200 packets; every 15 ms lost none.
The sound of one app is stamped about 20 ms (17 to 23) earlier than the same sound in the device output, so
it is shifted back.

## Hotkeys (`src/daemon/hotkey.rs`)

- Background input without a hook: [RAWINPUTDEVICE](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-rawinputdevice), [RAWKEYBOARD](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-rawkeyboard), [About Raw Input](https://learn.microsoft.com/en-us/windows/win32/inputdev/about-raw-input)

Not confirmed by a source: that UIPI hides raw input of elevated games from a normal process. This is
general knowledge, and the reason for the "Allow it there" button. It starts a helper that runs as
administrator and can do nothing but report the hotkey. The recorder itself refuses to run with such
rights, because it starts FFmpeg from folders that other programs can write to
(`src/daemon/admin.rs`). System DLLs are taken from System32 only:
[/DEPENDENTLOADFLAG](https://learn.microsoft.com/en-us/cpp/build/reference/dependentloadflag), [SetDefaultDllDirectories](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-setdefaultdlldirectories).

## Files, cutting and export (`src/daemon/mkv.rs`, `src/ffmpeg/builder.rs`)

- Clips go through a small Matroska stream, because raw H.264 has no timestamps and variable frame rate would be lost: [RFC 9559](https://www.rfc-editor.org/rfc/rfc9559.html), [FFmpeg formats](https://ffmpeg.org/ffmpeg-formats.html)
- `atempo` range, and `fps` with `start_time` to keep variable-rate clips in sync: [FFmpeg filters](https://ffmpeg.org/ffmpeg-filters.html)
- Progress output: [ffmpeg -progress](https://ffmpeg.org/ffmpeg.html)
- Re-encoded lead-ins need their own parameter sets: [VideoHelp](https://forum.videohelp.com/showthread.php?p=2356131), [ffmpeg-devel](https://mail-archive.com/ffmpeg-devel@ffmpeg.org/msg169771.html)

Measured: a spliced HEVC file must be tagged `hev1`. With `hvc1` the MP4 muxer drops the second
parameter set and everything after the splice fails to decode.

## Discord limit

- 20 MB for free accounts since 13 August 2026: [Dexerto](https://www.dexerto.com/entertainment/discord-raises-free-upload-limit-to-20mb-after-lowering-it-two-years-ago-3398251/), [AllThings.How](https://allthings.how/discord-doubles-the-free-file-upload-limit-to-20mb/). Discord's own [help page](https://support.discord.com/hc/hi-in/articles/25444343291031-File-Attachments-FAQ) was only seen through quotes.
