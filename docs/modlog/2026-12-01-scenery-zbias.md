## Blended scenery's ZBIAS 8 as retail's DXVK depth bias (2026-12-01)

- FUN_1017c9c0 sets D3DRS_ZBIAS DAT_10631f18 = 8 (1 on ATI) for MMB bit-31 (blended) models and DAT_10632038 = 0
  for the rest; furniture (FUN_101844c0) sets none. Effects and the shadow / ground passes use no ZBIAS.
- The retail install here runs on DXVK 3.1.1's d3d8, which maps ZBIAS z to D3D9 DEPTHBIAS -z / 65535 in depth,
  constant only: about 1.22e-4, 2048 steps of a D24 buffer. Ours was a constant of -8 steps, about 4.8e-7, an
  inferred stand-in from 2026-10-22.
- So the light pools laid on a floor or wall as blended scenery (the sunlight on the Port Bastok Mog House rug, the
  light behind a Mog House window, fireplace glows, Windurst Mog House entrances at night) z-fought the surface
  under them, worst at a slant and while the camera moved. render/mod.rs SCENERY_ZBIAS is now constant -2048, no
  slope: Depth32Float steps by 2^-24 from depth 0.5 (0.2 from the eye with near 0.1), as D24 does.
