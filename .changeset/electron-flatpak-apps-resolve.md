---
"domicile": patch
---

`domicile open --electron` finds a Flatpak app's files from its `flatpak run` entry, and runs its main process outside the sandbox with the sandbox's `HOME` and XDG directories under `~/.var/app/<id>`, so its settings and sign-ins stay where Flatpak keeps them. The main process is confined with Landlock to the files its Flatpak allows.
