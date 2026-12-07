---
title: "Where a container ends: four boundaries of Kubernetes security"
description: "Kubernetes security is mostly about who can write what, and who reads it later with more privilege. Four bugs fixed in litek8s 0.2.27 show how."
date: 2026-12-06
tags: [security, kubernetes, node-agent, volumes]
docs: [auth, limitations, networking]
translation: es/donde-termina-un-contenedor
---

Kubernetes security is usually explained with its big pieces: RBAC,
Pod Security Standards, NetworkPolicy, Secrets. They matter, but most real
bugs live somewhere smaller: a place where something with **little
privilege writes** a value, and something with **a lot of privilege reads
it later** and trusts it.

A container writes files. An API client writes objects. The node agent,
running as root, reads both. Every boundary is a question: *can what was
written make the privileged reader do something it should not?*

0.2.27 fixes four places in litek8s where the answer was yes. None of them
is new to Kubernetes: upstream hit the first two in 2017. They are worth
walking through because they show the pattern better than any checklist.

## 1. A path is not a thing

A pod can mount part of a volume with `subPath`:

```yaml
volumeMounts:
- name: data
  mountPath: /var/lib/app
  subPath: app
```

The node agent turns that into a bind mount of `<volume>/app`. The volume
is an emptyDir or a persistent volume, so **the containers of the pod can
write into it**. One of them can replace `app` with a symlink to `/`. The
next container that mounts the subPath asks the runtime to bind
`<volume>/app`, the kernel follows the link, and the container has the
node's root filesystem. That is
[CVE-2017-1002101](https://github.com/kubernetes/kubernetes/issues/60813).

Checking the path first is not enough. Between the check and the mount,
another container can swap the directory for a link. A path is just a name,
and names get resolved again every time they are used.

The fix is to stop passing names around. The agent now opens the subPath
one component at a time from the volume's root, with `O_NOFOLLOW`, and
refuses `..` and any symlink. It then bind-mounts **the open file
descriptor** (`/proc/self/fd/N`) onto a staging directory the containers
cannot write to, and hands that to crun. What gets mounted is exactly what
was checked. The `chmod 0777` that makes fresh volumes writable goes
through the same descriptor, so it can no longer be aimed at `/etc`.

## 2. Read-only means read-only

configMap, secret, downwardAPI and projected volumes are files the agent
writes on the node and updates when the object changes. In Kubernetes they
are always mounted read-only, whatever `readOnly` says. That rule came
from [CVE-2017-1002102](https://github.com/kubernetes/kubernetes/issues/60814):
a container that can write into the directory can plant symlinks that the
kubelet's next update follows, and delete files on the node.

litek8s forced read-only only on the service account token. Every other
API data volume was writable from inside the container. Now all four kinds
are read-only. No application should notice: in real Kubernetes, writing
there has always failed with "read-only file system".

## 3. An API object is input, too

The service proxy turns Services and Endpoints into iptables rules,
something like:

```
-A LITEK8S-SERVICES -d 10.43.0.20/32 -p tcp --dport 80 -j DNAT --to-destination 10.42.0.5:8080
```

The backend address came straight from the Endpoints object and went into
`iptables-restore` as text. RBAC decides who may write Endpoints, and
plenty of controllers and users can. An address with a newline in it ends
one rule and starts another, written by root, on every node.

The lesson is older than Kubernetes: **parse, don't copy**. Addresses are
now parsed as IP addresses and written back from the parsed value. Ports
must be 1 to 65535, and anything else is skipped. A value that went through
a parser cannot carry a second rule.

## 4. Files on the server are part of the API

A litek8s server keeps its signing keys in its data directory: `sa.key`
signs every service account token, and `tls.json` holds the seed of the
client CA that signs the admin's certificate. They were written with the
default umask, so on most systems **any local user could read them**. With
either one, that user can mint a credential the API server accepts as
cluster-admin. RBAC, audit and authentication all trust these keys, so
anyone who can read them gets past all three.

They are now created `0600` from the start, not written and then
`chmod`ed, which leaves a short window. They are replaced atomically, and
files left by older versions are tightened when the server starts.

## The pattern

Put the four side by side:

| who writes | what | who reads it, with what privilege |
|---|---|---|
| a container | a symlink in its volume | the agent, mounting as root |
| a container | files in an API data volume | the agent, updating as root |
| an API client | an Endpoints address | the proxy, writing root's firewall |
| anyone on the server | nothing; they read a key | the API server, which trusts it fully |

The same habits close all of them. Name the boundaries out loud. Resolve
paths once, without following links, and keep using what you resolved.
Make writable only what must be writable. Parse every value that crosses
a boundary. Treat key files as part of your API, because they are.

None of this replaces RBAC or Pod Security. Those decide who gets to write.
The habits above decide what can still happen once someone does.

The fixes are in 0.2.27, with tests for each. The subPath one has a mount
step that only runs on Linux, so it is worth a look on your own nodes after
upgrading.
