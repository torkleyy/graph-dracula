# Changed libraries

## epaint

[epaint](https://github.com/emilk/egui/tree/main/crates/epaint) 0.38.1, which draws the interface for egui. In the web version, the browser
measures and draws the characters instead of three libraries that take up more than 1 MB there. The desktop version runs the original code.

- `src/text/browser_face.rs` takes the place of `font_face.rs`.
- `src/text/browser.rs` has the few types that the other files use of these libraries.
- `epaint.patch` has the changes to all other files. Benchmarks and what only they and the tests need are left out.

The fonts come from `web/*.woff2`, which have the same content as `assets/*.ttf`. `src/theme.rs` names their characters and heights.

For a new version of egui, copy the new epaint over this one, without the two files above and `epaint.patch`, and apply the patch:

```sh
patch -d vendor/epaint -p1 < vendor/epaint.patch
```
