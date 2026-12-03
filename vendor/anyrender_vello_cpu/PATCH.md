# Vendored `anyrender_vello_cpu 0.18.0`: scene crop transport

Bead: `glisk-2hp.19.11`. Exact copy of crates.io `anyrender_vello_cpu 0.18.0`
plus the opt-in API below. `new()` and `finish()` keep the legacy path and
output byte-for-byte.

## API

```rust
impl VelloCpuScenePainter {
    pub fn with_scene_size(
        scene_width: u16,
        scene_height: u16,
        target_width: u16,
        target_height: u16,
    ) -> Result<Self, SceneCropError>;

    pub fn scene_size(&self) -> (u16, u16);
    pub fn target_size(&self) -> (u16, u16);

    pub fn finish_with_scene_origin(
        self,
        origin: (i32, i32),
    ) -> Result<Pixmap, SceneCropError>;
}

pub enum SceneCropError {
    EmptyScene,
    EmptyTarget,
    Origin(vello_cpu::RasterizeError),
}
```

`finish_with_scene_origin` rasterizes the recorded document-space scene into the
bounded target. Target row `r` shows scene row `r + origin.y`; paint sampling
stays in scene coordinates. The origin is validated before allocating the
target, so a rejected origin cannot reserve a viewport buffer.

`finish()` ignores the opt-in target size and still returns a scene-sized
pixmap, preserving current callers.

## Bounds

The target is exactly `target_width * target_height * 4` bytes. The painter does
not allocate any document-height backing image. Scene row state remains the
Vello CPU `O(scene_height / 4)` bucketer bound.
