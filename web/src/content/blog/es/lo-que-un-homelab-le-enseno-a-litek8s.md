---
title: "Tres servidores, una respuesta: lo que un homelab le enseñó a litek8s"
description: "Una VM al 89% de memoria que usaba 270 MB y dos bugs de HA que un solo servidor no muestra: top y la UI veían un nodo de tres. Dos releases en un día."
date: 2026-12-23
tags: [homelab, ha, proxmox, observabilidad, ui]
docs: [ha, observability, ui, clusters]
lang: es
translation: what-a-home-lab-taught-litek8s
series: homelab
draft: true
---

El laboratorio de las dos primeras partes tiene tres VMs, lk1 a lk3, con
1 vCPU y 1 GB cada una. lk1 y lk2 viven en una MacBook Pro de 2012 con
Proxmox, y lk3 en una ThinkPad. Las tres forman un cluster de litek8s con
tres servidores sobre Raft, instalado con `litek8s cluster apply`. Delante,
en el host de Proxmox, corre `litek8s lb`, que manda cada petición al
primer servidor sano.

Un cluster de desarrollo es un solo servidor. Las pruebas de HA levantan
tres servidores en un proceso y le preguntan a cada uno directamente.
Ninguno de los dos tiene un balanceador que siempre elige el mismo
servidor, ni una persona mirando un panel. El laboratorio tenía las dos
cosas, y en dos días dejó una cifra que mentía, dos bugs y dos releases.

## La VM al 89% que usaba 270 MB

El primer aviso fue una captura del panel de Proxmox: lk1 al 89.28% de su
memoria. Dentro de las VMs, el cuadro era otro:

| VM | Proxmox muestra | usado según `free -m` | RSS de litek8s |
|---|---|---|---|
| lk1 | 894 MiB | 271 MiB | 43 MB |
| lk2 | 1027 MiB | 272 MiB | 45 MB |
| lk3 | 806 MiB | 282 MiB | 49 MB |

La pista fue lk2, por encima de sus propios 1024 MiB. Las tres VMs tenían
`balloon: 0` en su configuración, lo que quita el dispositivo
virtio-balloon. Sin él, el invitado no informa nada y Proxmox usa lo que ve
el host: el RSS del proceso QEMU (920,744 kB en lk1). Eso cuenta cada
página que el invitado tocó alguna vez, caché incluida, más lo que gasta el
propio QEMU. Un kernel invitado no devuelve páginas, así que en una VM de
1 GB esa cifra solo sube hacia el techo.

El arreglo fue borrar el ajuste, lo que devuelve el dispositivo por
defecto:

```bash
qm set 9000 --delete balloon     # la plantilla, para que los clones nuevos lo tengan
qm set 101 --delete balloon && qm reboot 101   # luego 102, luego 103
```

Con `memory: 1024` y sin valor de `balloon`, el mínimo es igual al máximo:
nunca se le quita memoria al invitado, el dispositivo solo informa. Es un
cambio de hardware, así que cada VM necesitó un reinicio. Las reiniciamos
una por una, esperando a que su nodo volviera a Ready antes de la
siguiente. El cluster nunca perdió el quórum. Después Proxmox mostraba 311,
317 y 315 MB, con unos 700 MB libres en cada invitado.

No era un bug de litek8s. Pero es lo primero que hay que revisar antes de
culpar al binario, y llevó menos de diez minutos.

## Un `top` que veía un nodo

Esa misma noche, con los tres nodos Ready, `kubectl top nodes` mostraba
uno solo. Cuál, dependía de a quién le preguntaras:

```text
== vía lk1          == vía lk2          == vía lk3
lk1  4m   247Mi     lk2  11m  225Mi     lk3  5m   228Mi
lk2  <unknown>      lk1  <unknown>      lk1  <unknown>
lk3  <unknown>      lk3  <unknown>      lk2  <unknown>
```

PromQL coincidía: `count by (node) (node_memory_MemTotal_bytes)` devolvía
un nodo. La red estaba bien: el `:10250/metrics/resource` de cada nodo
respondía 200 desde los otros en unos 50 ms.

La causa estaba en cómo viajan las muestras. El agente de cada nodo envía
sus métricas por su conexión con un API server, y ese servidor las guarda
en su propia base de series temporales, local. Esa base no se replica por
Raft. En un cluster donde cada servidor también corre pods, cada agente
embebido se conecta a su propio servidor, así que cada base termina con
exactamente un nodo. Detrás del balanceador, `top` siempre mostraba lk1. Y
cada servidor evaluaba las reglas de alerta con sus datos parciales, así
que la misma alerta podía saltar tres veces.

Eso fue el [issue #75](https://github.com/jairoFernandez/litek8s/issues/75),
y el arreglo, [#76](https://github.com/jairoFernandez/litek8s/pull/76),
deja el almacenamiento por servidor y reparte las lecturas:

- Una consulta le pide a los otros servidores las series que coinciden, por
  un endpoint interno nuevo, `POST /apis/server.litek8s.dev/v1/obs/select`,
  autenticado con el secreto del cluster, y las une con las suyas.
- El estado de los objetos, que cada servidor recoge del almacén
  replicado, cuenta una vez: los demás dejan fuera
  `job="kube-state-metrics"`.
- Los valores viajan como `f64::to_bits`, para que las marcas de staleness
  de Prometheus (NaN) sobrevivan al JSON.
- Un servidor que no responde en 5 s queda fuera durante 15 s, para que un
  servidor caído no frene cada consulta.
- Solo el líder evalúa las alertas. Los demás le reenvían los endpoints de
  alertas.

Después, el CI encontró un hueco que el laboratorio no había visto. Un
servidor entra al cluster un momento antes de que arranque su
observabilidad. Una consulta que le llegaba en ese hueco recibía
`404 observability is off on this server`, y el servidor quedaba fuera
15 s, más de lo que esperaba la prueba.
[#77](https://github.com/jairoFernandez/litek8s/pull/77) separa los dos
casos: un servidor que no responde sigue quedando fuera, pero uno que
responde con un error respondió rápido, así que se le vuelve a preguntar en
la siguiente consulta.

Tras la actualización, los tres servidores daban la misma tabla:

```text
NAME   CPU(cores)   MEMORY(bytes)
lk1    15m          262Mi
lk2    6m           278Mi
lk3    3m           231Mi
```

El issue se abrió a las 02:19 UTC y el arreglo se fusionó a las 03:18.
[0.2.31](https://github.com/jairoFernandez/litek8s/releases/tag/v0.2.31)
se publicó a las 06:01.

## La UI que veía un nodo

La siguiente captura venía de `litek8s ui --context homelab`. En Home, bajo
"workloads · nodes", aparecía lk1 y nada más. No había fila "cluster (3)".

`top` ya estaba arreglado, pero Home no dibuja con muestras guardadas.
Pregunta a `/litek8s/v1/{cpu,memory,disk}?node=*`, informes de cada máquina
medidos en el momento. El bug tenía la misma forma:

```text
$ kubectl get --raw '/litek8s/v1/memory?node=*'
vía lk1 -> [lk1]    vía lk2 -> [lk2]    vía lk3 -> [lk3]
vía el balanceador, 5 de 5 -> [lk1]
```

Cada servidor respondía con su propia máquina más los agentes conectados a
él. Pedirle a lk1 `?node=lk2` fallaba con "not connected".
El [issue #80](https://github.com/jairoFernandez/litek8s/issues/80) y
[#81](https://github.com/jairoFernandez/litek8s/pull/81) hicieron con los
informes de máquina lo que #76 hizo con las métricas:

- Una ruta interna nueva, `POST /apis/server.litek8s.dev/v1/machine`. Un
  servidor le pregunta a todos los demás en paralelo y une las respuestas
  por nodo.
- Un servidor que no responde se convierte en una fila de error para su
  nodo. Los tiempos límite son 4 s, o 32 s para el disco, algo más de lo
  que un servidor le da a sus propios agentes.
- `?node=<nombre>` llega a un nodo conectado a otro servidor.
- En HA, un servidor informa de su máquina con su nombre de miembro y no
  con su hostname, como ya hacían sus métricas.

La prueba nueva le pide a cada uno de tres servidores la memoria, la CPU y
el disco de todos los nodos. Fallaba en main con un nodo por servidor y
pasó con el arreglo.

Para probarlo antes de un release, compilamos un binario estático musl
como lo hace el workflow de release, en `rust:1.90-alpine`, y lo
desplegamos con `litek8s cluster apply --binary`. Ahora cada servidor
respondía con los tres nodos, pero en el orden en que iban contestando los
demás, que podía cambiar de una petición a otra. Un segundo commit ordena
los informes por nombre de nodo, el mismo orden responda quien responda.
La prueba ahora comprueba ese orden sin ordenar ella misma el resultado.

## Del merge al `brew upgrade`

El release 0.2.32 siguió el camino de siempre, y el laboratorio mostró
cuánto tarda cada paso:

| paso | qué pasa |
|---|---|
| PR "Release 0.2.32" | versión en `Cargo.toml`, `Cargo.lock` y el changelog; requiere revisión |
| tag `v0.2.32` | un tag anotado sobre el commit del merge |
| `release.yml` | tarballs para linux x86_64, linux aarch64 y darwin arm64, un SBOM y `SHA256SUMS`, en un release borrador |
| publicar | el borrador pasa a Latest |
| `footprint.yml` | vuelve a medir litek8s contra k3s mínimo en invitados KVM de 2 vCPU / 1 GiB: 28 min |
| tap de Homebrew | se actualiza cada 3 horas, o se lanza a mano cuando termina footprint |

El release se publicó a las 23:34 UTC, footprint terminó a las 00:02 y el
tap se lanzó a las 00:03. En el laboratorio:

```bash
litek8s cluster apply -f cluster.yaml --release v0.2.32
```

`cluster apply` apunta el contexto del kubeconfig al primer servidor, así
que el último paso fue devolverlo al balanceador. Después, `top` daba las
mismas tres líneas por el balanceador y por cada servidor, y los endpoints
de la UI listaban `lk1 lk2 lk3` para memoria, CPU y disco.

## El patrón

Los dos bugs tenían una sola causa. Raft replica el almacén, pero un
servidor también guarda estado propio: las muestras que le envían sus
agentes, los agentes conectados a él, la máquina donde corre. Lo que lea
ese estado tiene que preguntarle a los otros servidores, o responde por un
tercio del cluster. Las pruebas que le preguntan a cada servidor
directamente pasan igual. Un balanceador que siempre elige el mismo
servidor, no.

Algunas lecturas siguen siendo locales. Según
[#76](https://github.com/jairoFernandez/litek8s/pull/76), los endpoints
`series` y `labels` de Prometheus, que Grafana usa para sus variables,
responden desde el almacén del propio servidor. La
[documentación de HA](/es/docs/ha/) lista qué se reenvía y qué no.

Lo que nos llevamos de estos dos días:

- **Revisa el panel antes que el binario.** Lo que el host ve de la
  memoria de una VM no es lo que ve el invitado.
- **Pon un balanceador delante del cluster de pruebas.** "Qué servidor
  respondió" es una variable que vale la pena probar.
- **Cada almacén por servidor necesita un reparto de lecturas, o una nota
  en la documentación.**
- **Un homelab encuentra lo que el CI no.** Corre toda la noche, nadie lo
  reinicia y alguien lo mira.

Al laboratorio le quedaba una cosa por mostrar. La parte 4 empieza con una
alerta de temperatura a medianoche.
