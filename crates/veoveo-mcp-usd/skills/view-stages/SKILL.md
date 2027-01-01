---
name: view-stages
description: Find USD scenes published by active MCP providers, report what a stage holds, render it to a PNG in Artifact, and open it in the viewer. Use when a task names a USD stage or scene, or asks to see, check or picture one.
---

# View stages

1. Call `usd__list_scenes` with no arguments for published scenes. Pass `nextCursor` unchanged as `cursor` with the
   same filters until it is absent. When `restart` is true discard earlier pages and start over. When `incomplete`
   is true a missing scene may be temporarily unavailable. Include supporting layers with `include_layers`.
   Use each scene's `repository.id`, `path` and its exact `revision` prefixed with `@` as `branch`. A provider can
   publish a historical revision. Never guess a branch or search repository trees to fill a gap.
2. Call `usd__inspect_stage` with `repository`, `branch` and `path` to see its layers, time range, cameras, variant sets and
   payloads, and any dependency the repository does not hold.
3. Call `usd__render_stage` with the same three, as a Task, to draw one frame on the GPU:
   - `time`, a time code in the stage's range; by default its start.
   - `camera`, either `{"prim": "/path"}`, one of the stage's cameras, or `{"eye": [x, y, z], "focus": [x, y, z]}`; by
     default the whole stage is framed.
     Nothing reports where a prim is, so a close-up is guesswork: unless the person gave a view, render the default once and
     give them the viewer's address below, where they can look closer themselves.
   - `variants`, a list of `{"prim", "set", "selection"}`.

   Its product's `resultUri` is the PNG in Artifact, whose metadata names the repository, revision and path. Renders can be
   found later with `artifact__search_knowledge`.
4. To let a person look, give them `{hub}/view/lore/{repository}/{branch}/{path}`, with the repository's `id`, where `{hub}` is
   the Hub's origin, in a Computer `COMPUTER_HUB_URL` without its path. It opens the viewer with its panels for scenes, prims,
   variants, payloads, time and cameras. `ui://usd/scenes` browses the same scenes.
5. To show a person a render, give them `{hub}/view/artifact/{artifact_id}/{name}`. They need no share link: leave its release
   state alone.
