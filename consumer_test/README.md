# Mocked consumer repo

This directory isn't part of antlir. CI moves it out of the checkout,
generates a `.buckconfig` that takes antlir as an external git cell pinned
to the exact commit under test, and builds it there.

That separation is the point. Fedora 45 exists only here, with real repos and a real image that CI builds and inspects, so anything in
antlir core that needs to know a flavor's name in advance will fail this
build rather than quietly working because the flavor happened to live in
the same repo. The toolchains and platforms are copied from antlir's public
tree, the way a real consumer would start from that template.

Keep this commit on top of the stack and add core features underneath it.
Exporting it as a pull request is annoying enough that we don't want to
redo that every time the consumer surface grows.
