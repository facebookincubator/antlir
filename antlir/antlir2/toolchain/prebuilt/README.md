# Prebuilt antlir2 toolchain (local iteration)

The `antlir2-prebuilt` toolchain unpacks a release archive instead of
building antlir2 from source. Real releases come from the `antlir2`
msdk.builder in `//antlir/antlir2/facebook/msdk`; publishing through
msdk is slow and permission-heavy, so for local development build the
archive straight from the builder output and iterate against it:

```bash
fbcode/antlir/antlir2/toolchain/build-prebuilt-archive.sh
buck2 build <any layer target> \
    -m 'antlir//antlir/antlir2/cfg:toolchain_source[prebuilt]'
```

The script writes `prebuilt/antlir2.tar.gz` (not checked in) with the
builder layout: `antlir2/antlir2`, `analyze/analyze` and
`plugins/<name>.so` plus `plugins/<name>.libs`. Re-run it whenever the
toolchain binaries change. Once an msdk package is published, the
matching `msdk.download` in `//antlir/antlir2/facebook/msdk` provides
the same layout from CDN and the prebuilt root can point at it.

Outside fbsource the prebuilt toolchain is an installed package
instead of an archive, and it doesn't need a modifier: a project names the
package as its antlir external cell and the binary and plugin targets
resolve to the libexec beside it.
See `packaging/README.md` at the root of the repo.
