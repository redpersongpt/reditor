# Reditor

A small, fast video editor for Windows. Drop in your clips, cut them, add music, and export. That's it.

![Reditor](docs/screenshot.png)

## What it does

- **Cut and arrange**: trim by dragging a clip's edge, split, move, snap, undo. Every cut lands on an exact frame.
- **Speed**: hold **Ctrl** and drag a clip's edge to speed it up or slow it down (0.25x to 4x).
- **Music and sound**: up to 6 audio tracks and a volume for every clip. **Soft sound** holds down loud bangs and keeps quiet details audible.
- **Color**: saturation, vibrance, contrast, brightness, matte blacks and sharpness.
- **Motion blur**: blurs along the real movement in the picture. Text and overlays that stay in place remain sharp, and you can mark one more area to leave alone.
- **YY Movement preset**: a dark, contrasty look with motion blur, in one click.
- **Fades**: picture and sound together, at the start and at the end.
- **Export**: high quality, fit to a file size (8, 10, 25, 50 MB or your own), or lossless. Up to 4K, always MP4.

Your original files are only read, never changed.

## Install

1. Download `Reditor.exe` from the [Releases](https://github.com/redpersongpt/reditor/releases) page.
2. Install [ffmpeg](https://ffmpeg.org), which Reditor uses to read and write video:

   ```
   winget install Gyan.FFmpeg
   ```

   Or put `ffmpeg.exe` and `ffprobe.exe` in the same folder as `Reditor.exe`.
3. Start `Reditor.exe`. Windows may warn about an unknown publisher, because the program is not signed. Choose **More info**, then **Run anyway**.

## Your first video

1. Drop your clips into the window. They line up on the video track.
2. Drag the edges of a clip to trim it. To cut something out of the middle, move the playhead there and press **S**, then delete the part you don't want with **Shift+Del**.
3. Click **Add music** and pick a song.
4. Click a clip to change its volume, speed and color. Click an empty spot to find the fades.
5. Click **Export**.

## Shortcuts

| Key | Action |
| --- | --- |
| Space | Play / pause |
| S | Split at the playhead (the selected clip, or every track if none is selected) |
| Del | Delete the selected clip |
| Shift+Del | Delete and close the gap |
| ← → | One frame back / forward (with Shift: one second) |
| Ctrl + wheel | Zoom the timeline |
| Ctrl+Z / Ctrl+Y | Undo / redo |
| Ctrl+S | Save the project |

## Good to know

- Projects are saved as `.reditor` files. They point to your videos and do not contain them, so keep the videos where they are.
- To keep playback smooth, Reditor makes small copies of your videos in `%TEMP%\reditor_preview`. Copies not used for two weeks are deleted. Exports always use the originals.
- Exporting with motion blur takes a while: every frame is compared with its neighbors.
- Not every player can open a lossless export. VLC can.

## Export from the command line

```
reditor --render project.reditor --out video.mp4 --mode hq --res 1440 --fps 60
```

| Option | Values |
| --- | --- |
| `--mode` | `hq` (default), `size`, `lossless` |
| `--mb` | file size for `--mode size`, default 8 |
| `--res` | `auto` (default), `source`, `2160`, `1440`, `1080`, `720`, `480` |
| `--fps` | default: same as the source, at most 60 |
| `--gpu` | encode on an NVIDIA card (`hq` only) |

## Build it yourself

You need [Rust](https://rustup.rs) and ffmpeg.

```
cargo build --release
cargo test --release
```

Tests that make real videos are skipped when ffmpeg is not found. Reditor is built and tested on Windows only.

| File | Contents |
| --- | --- |
| `src/app.rs`, `src/timeline.rs` | the window and the timeline |
| `src/model.rs` | projects, clips and editing operations |
| `src/render.rs` | export |
| `src/flow.rs` | motion blur |
| `src/frame.rs` | color |
| `src/preview.rs`, `src/proxy.rs`, `src/audio.rs` | playback |

Bug reports and pull requests are welcome.

## License

[MIT](LICENSE). ffmpeg is a separate program with its own license and is not included.
