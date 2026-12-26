---
name: pre-run
description: Before code is written, the current API of the libraries the change uses, read from their installed packages
---
Below is the current API of libraries this change uses, read from the
packages installed for the project, at the versions it builds with: the
parts that look relevant to the request, not all of it. Where it differs
from what you remember (a method renamed, moved, deprecated or with other
arguments), follow it: the project builds against these versions. It
saves you reading the library's source, and that's all: it says nothing
of the project's own code. Still find and read that as you would without
it, searching with `grep` and reading with `explore`, before you answer
or change anything. When the request isn't about this API, leave it be.
