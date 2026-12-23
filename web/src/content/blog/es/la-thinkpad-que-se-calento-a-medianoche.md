---
title: "La ThinkPad que se calentó a medianoche: un servidor de Raft sin líder y una espera que no esperaba"
description: "A las 00:34 llegó una alerta de 85 °C. Un servidor de litek8s se quedó sin líder y giraba a 100% de CPU por una espera de 200 ms que volvía al instante."
date: 2026-12-23T13:00:00Z
tags: [homelab, ha, raft, depuración, rust, tokio]
docs: [ha, multi-node]
lang: es
translation: the-thinkpad-that-overheated-at-midnight
series: homelab
---

A las 00:34 sonó el teléfono. Un mensaje de Telegram del homelab:

```
Temperatura alta: 85 °C: La CPU lleva 3 min por encima de 85 °C.
Revisa que las rejillas de la ThinkPad no estén tapadas y que esté
sobre una superficie dura.
```

La ThinkPad estaba donde siempre, sobre la mesa, con la tapa cerrada y
sin hacer nada. Tres minutos después se abrió la tapa y se pulsó el botón
de encendido, y se apagó de forma ordenada. A la mañana siguiente tocaba
averiguar qué la había calentado.

Pista: media hora antes, a las 00:00, la otra máquina del laboratorio se
había apagado como cada noche.

## El montaje

Para quien llega a esta parte de la serie: dos portátiles viejos con
Proxmox y un control plane de litek8s replicado en tres VMs.

| host | qué es | VMs |
|---|---|---|
| `pve` | MacBook Pro 2012, se apaga a las 00:00 y se enciende a las 07:00 | lk1, lk2 |
| `pve2` | ThinkPad Yoga 12, encendida 24/7 | lk3 |

lk1, lk2 y lk3 son los tres servidores del cluster, con Raft entre ellos.
Cada uno tiene 1 vCPU y 1 GB. Dos de los tres viven en la Mac. Eso va a
importar.

## Lo que dicen los registros

Proxmox guarda un minuto a minuto de la CPU de cada VM. Lo que mostró
para lk3 no dejaba dudas:

| hora | CPU del host | CPU de lk3 | load |
|---|---|---|---|
| 23:59 | 0.9% | 1.2% | 0.09 |
| 00:00 | 0.9% | 1.2% | 0.06 |
| 00:01 | 16.6% | 63.4% | 0.29 |
| 00:02 | 25.8% | **100.1%** | 0.74 |
| … | 25.8% | 100.1% | 1.00 |
| 00:37 | 25.8% | 100.1% | 1.00 |

El host tiene 4 hilos. Una vCPU al 100% es un cuarto de la máquina, y
este i7-5600U, con 76–87 °C casi en reposo, no tiene margen para eso. En
33 minutos llegó a 85 °C.

En el journal de la ThinkPad, a las 00:00:27:

```
corosync[1044]: [CFG   ] Node 1 was shut down by sysadmin
corosync[1044]: [QUORUM] This node is within the non-primary component
                         and will NOT provide any services.
```

Que Proxmox pierda el quórum es lo esperado: la Mac tiene 2 votos y la
ThinkPad 1. Lo interesante estaba dentro de lk3, que se había quedado sola.

## Un log tranquilo y una CPU llena

El log de litek8s en lk3 era casi aburrido. 2622 líneas en 37 minutos, casi
todas iguales:

```
raft: ERROR while requesting vote error=Unreachable node: failed to
      connect to 192.168.0.142:6444: Host is unreachable
apiserver: lease of node lk3: the write to leases.coordination.k8s.io
      "lk3" may not have been applied: timed out: no leader (504)
```

Una petición de voto por par cada ~2 segundos y una renovación de lease
fallida de vez en cuando. Eso no llena un núcleo. Algo estaba girando sin
escribir nada.

## Reproducirlo sin apagar nada

No hacía falta esperar a la medianoche. Bastaba con dejar a lk3 sin sus
pares. Las VMs no traen `iptables` ni `nft`, pero sí `ip route`:

```bash
# deshacerlo solo en 150 s, pase lo que pase con la sesión
sudo systemd-run --on-active=150 --unit=deshacer-aislamiento \
  sh -c "ip route del unreachable 192.168.0.141; ip route del unreachable 192.168.0.142"
sudo ip route add unreachable 192.168.0.141
sudo ip route add unreachable 192.168.0.142
```

lk1 y lk2 conservan el quórum entre ellas, así que el cluster sigue
funcionando mientras tanto. A los veinte segundos:

```
%Cpu(s):100.0 us,  0.0 sy,  0.0 ni,  0.0 id
    PID USER   %CPU  %MEM     TIME+ COMMAND
    652 root   99.9   4.3   0:09.73 litek8s
```

Con `top -H` se ve qué hilo es:

```
    PID  %CPU     TIME+ COMMAND
    720  99.9   0:28.67 tokio-rt-worker
    662   0.0   0:00.04 raft-log-flush
    663   0.0   0:00.41 raft
```

No era Raft. Raft corre en su propio runtime, con hilos llamados `raft`, y
estaba quieto. El que giraba era un worker del runtime principal, el que
atiende la API.

## La espera que no esperaba

Cuando un servidor de litek8s recibe una escritura y no conoce al líder,
espera a que haya uno. El código hacía esto en tres sitios:

```rust
let mut m = self.raft.metrics();
let _ = tokio::time::timeout(Duration::from_millis(200), m.changed()).await;
```

La idea: esperar hasta 200 ms a que cambie el estado de Raft (por ejemplo,
que termine una elección) y volver a mirar. Parece razonable. No espera
nada.

`Raft::metrics()` en openraft 0.9 devuelve esto:

```rust
pub fn metrics(&self) -> watch::Receiver<RaftMetrics<...>> {
    self.inner.rx_metrics.clone()
}
```

Un `tokio::sync::watch::Receiver` recuerda la última versión del valor que
vio, y `changed()` vuelve en cuanto hay una más nueva. Al clonarlo, la copia
hereda esa versión. El receptor que guarda openraft nunca marca nada como
visto, así que su versión es la del valor inicial. Cada clon nace
"atrasado", y su `changed()` vuelve al instante, siempre.

Así que el bucle hacía: ¿hay líder? no. Espero hasta 200 ms… vuelvo ya.
¿Hay líder? no. Así hasta el plazo de la escritura, 15 segundos. Las
lecturas linealizables tenían el mismo patrón, con 10 segundos. Y como el
servidor renueva el lease de su nodo cada pocos segundos, siempre había una
escritura nueva girando cuando terminaba la anterior.

Con el cluster sano esto no se ve: casi siempre hay líder y el bucle sale a
la primera. Solo aparece cuando un servidor se queda sin líder un buen
rato. Por ejemplo, cuando apagas cada noche la máquina donde viven los
otros dos.

## El arreglo

Marcar el estado actual como visto antes de esperar:

```rust
/// Wait until Raft's state changes (an election ends, a leader is
/// heard) or `max` passes. `Raft::metrics()` clones a receiver openraft
/// never marks as seen, so its `changed()` returns at once: without
/// marking the current state seen first, a loop waiting for a leader
/// spins a core.
pub async fn raft_changed(&self, max: Duration) {
    let mut m = self.raft.metrics();
    m.borrow_and_update();
    let _ = tokio::time::timeout(max, m.changed()).await;
}
```

Los tres sitios (proponer una escritura, pedir el índice de lectura y
reenviar escrituras al líder) usan ahora este helper. Los otros bucles que
esperaban sobre `raft.metrics()` ya llamaban a `borrow_and_update()`. Por
eso funcionaban y nadie se había fijado en estos tres.

La prueba hace lo mismo que la medianoche: un cluster de tres servidores
en un proceso, mata a los dos que no son líder, manda una escritura y una
lectura al que queda y mide el tiempo de CPU del proceso durante 5 segundos
con `getrusage`:

```rust
assert!(cpu < wall / 4, "{} alone used {cpu:?} of CPU in {wall:?}", alone.name);
```

Sin el arreglo falla:

```
s2 alone used 8.991976s of CPU in 5.000503584s
```

Casi 9 segundos de CPU en 5: dos núcleos girando, uno por la escritura y
otro por la lectura. Con el arreglo, pasa.

Y en el homelab, con el binario arreglado en lk3 y la misma prueba de
aislamiento:

| lk3 sin pares | tiempo de CPU de litek8s |
|---|---|
| 0.2.32 | ~100 s en 100 s (un núcleo entero) |
| con el arreglo | 0.4 s en 150 s |

A los tres minutos se deshizo el aislamiento, lk3 encontró al líder y
volvió a servir sin reiniciar nada.

Issue [#83](https://github.com/jairoFernandez/litek8s/issues/83), arreglo
en [#84](https://github.com/jairoFernandez/litek8s/pull/84), publicado en la
[0.2.33](https://github.com/jairoFernandez/litek8s/releases/tag/v0.2.33).

## Qué hace un servidor de litek8s sin líder

El bug estaba en la espera, no en la estrategia, que vale la pena contar.
litek8s prefiere la consistencia a la disponibilidad. Un servidor solo
nunca se declara líder por su cuenta. Si lo hiciera, dos mitades de un
cluster partido podrían aceptar escrituras distintas (un split-brain).

| qué | sin líder |
|---|---|
| elecciones | se presenta como candidato cada ~2 s; necesita 2 de 3 votos y solo tiene el suyo |
| escrituras | espera hasta 15 s a que haya líder y responde 503/504; los clientes reintentan |
| lecturas normales | necesitan confirmar con el líder que no hay escrituras más nuevas; fallan a los 10 s con 503 |
| lecturas con `resourceVersion` | se sirven del almacén local, aunque pueda estar atrasado |
| balanceador | el servidor deja de estar listo y `litek8s lb --https-check` lo saca de la rotación |
| controladores | solo corren en el líder, así que se paran: nadie marca nodos `NotReady` |

A las 07:00, cuando la Mac vuelve, hay elección, aparece un líder, lk3 se
pone al día con el log y todo sigue. Así tiene que ser. Lo único que no
tenía que pasar era quemar un núcleo esperando.

## Lo que aprendimos del montaje

El bug es de litek8s, pero la topología lo dejó a la vista. Con dos de los
tres servidores en la misma máquina, apagar esa máquina deja al tercero en
minoría todas las noches. El cluster no puede servir escrituras de
madrugada, con o sin bug.

Si una de las VMs de la Mac viviera en la ThinkPad, al apagarse la Mac
quedarían dos de tres servidores con quórum y el cluster seguiría
funcionando de noche. Lo que no seguiría es el balanceador, que también
vive en la Mac. Es la próxima decisión del homelab.

Y una nota para quien escriba Rust con tokio: si un `watch::Receiver` llega
de otra librería, no sabes qué versión trae. Antes de esperar un cambio,
`borrow_and_update()`.
