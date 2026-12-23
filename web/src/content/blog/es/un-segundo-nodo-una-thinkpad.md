---
title: "Un segundo nodo: una ThinkPad, un puerto USB flojo y una pila CMOS gastada"
description: "Sumamos una ThinkPad Yoga 12 al homelab con Proxmox: votos de quórum, un adaptador USB-Ethernet que se caía y una VM que no podía migrar en vivo."
date: 2026-12-23
tags: [home lab, proxmox, hardware, ha]
docs: [ha, multi-node]
lang: es
translation: a-second-node-a-thinkpad
series: homelab
draft: true
---

En la parte anterior, una MacBook Pro de 2012 quedó corriendo Proxmox y tres
VMs, lk1, lk2 y lk3, con un control plane de litek8s replicado por Raft.
Funcionaba, pero los tres servidores vivían en el mismo hardware. Si se cae
la Mac, el cluster "de alta disponibilidad" se cae entero.

La solución obvia era otra máquina. Teníamos una ThinkPad Yoga 12 de 2015
guardada en un cajón. Esta es la historia de convertirla en el segundo nodo,
con todo lo que no salió a la primera.

## La máquina

| | MacBook Pro 2012 (`pve`) | ThinkPad Yoga 12 (`pve2`) |
|---|---|---|
| CPU | i5-3210M, Ivy Bridge, 2 núcleos / 4 hilos | i7-5600U, Broadwell, 2 núcleos / 4 hilos |
| RAM | 16 GB | 8 GB (su máximo) |
| Disco | SSD de 512 GB + HDD de 500 GB | SSD ADATA SU800 de 512 GB |
| Red | Ethernet integrada | **ninguna por cable** |
| IP | 192.168.0.139 | 192.168.0.140 |

El SSD era uno que teníamos de sobra: 2,5", SATA, 7 mm de grosor, el que
cabe en la bahía de la Yoga. SMART dijo que estaba sano: unas 6.700 horas
encendido, cero sectores dañados, casi sin desgaste.

La Yoga 12 no tiene puerto Ethernet, y Proxmox no puede poner VMs en un
puente sobre Wi-Fi. Así que le pusimos un adaptador USB 3.0 a Gigabit con
el chip más común del mercado, un Realtek RTL8153 (`0bda:8153`). Linux lo
reconoce sin instalar nada. Ese adaptador nos daría la mayor parte de los
problemas.

## La pila del reloj

Antes de instalar nada, la ThinkPad arrancó pidiendo la fecha. Es la pila
CMOS: cuando se agota, la BIOS olvida la hora y su configuración cada vez
que la máquina se queda sin corriente. Volvió a sus valores de fábrica, y
eso incluía la virtualización (VT-x) **apagada**. Hubo que entrar con F1,
poner la fecha y activar *Intel Virtualization Technology* otra vez.

La hora no importa: Proxmox la corrige por NTP al arrancar. Lo que importa
es que, tras un corte de luz que agote la batería principal, la ThinkPad se
queda **parada en ese aviso esperando una tecla**. Un servidor que necesita
que alguien pulse Enter no es un servidor. Mientras no cambiemos la pila, el
cargador conectado y la batería principal mantienen el reloj.

## Proxmox con dos nodos: el problema de los votos

Instalamos Proxmox 9.3 con la misma USB que en la Mac y lo actualizamos a
9.3.1 para que ambas coincidieran. Quedaba una decisión: ¿dos Proxmox
independientes o un cluster?

Un cluster de Proxmox necesita mayoría de votos (quórum). Con dos nodos de
un voto cada uno, si uno se apaga, el otro pierde la mayoría y queda
bloqueado: no puede arrancar VMs ni cambiar la configuración. Las que ya
corren siguen corriendo.

Elegimos el cluster, por el panel único y para poder mover VMs, pero con un
reparto desigual. La Mac es el nodo principal, así que recibe dos votos:

```
nodelist {
  node {
    name: pve
    nodeid: 1
    quorum_votes: 2
    ring0_addr: 192.168.0.139
  }
  ...
```

| Si se apaga… | Votos que quedan | Resultado |
|---|---|---|
| la ThinkPad | 2 de 3 | nada: la Mac sigue con quórum |
| la Mac | 1 de 3 | la ThinkPad no puede arrancar, parar ni cambiar VMs |

Dos detalles antes de unirla. Un nodo tiene que entrar al cluster **sin
VMs**, así que las VMs se crean después. Y el almacenamiento `hdd`, el disco
duro de la Mac donde van los backups, quedó marcado como exclusivo de `pve`
(`nodes pve` en `storage.cfg`). Si no, la ThinkPad lo daría por suyo y
fallaría al buscarlo. `pvecm create homelab` en la Mac, la unión de `pve2` y
el cambio de votos se hicieron sin reiniciar lk1, lk2 ni lk3.

## La alarma que no la despierta

La Mac se apaga a las 00:00 y vuelve a las 07:00 con una alarma del reloj
de tiempo real (RTC). La idea era hacer lo mismo con la ThinkPad. Hicimos
una prueba corta: se apagó a las 20:11 con el despertador puesto para las
20:14. A las 20:18 seguía apagada. Esta ThinkPad no respeta la alarma RTC
apagada, y hubo que encenderla con el botón.

La alternativa era suspenderla de noche, pero en la Mac la suspensión ya
había fallado como horario, y con un adaptador USB de red era otra cosa
más que podía no volver. Así que
**la ThinkPad quedó encendida 24/7**. Gasta poco, y eso tendrá
consecuencias.

De paso le limitamos la carga de la batería, porque una batería al 100 %
enchufada todo el día se degrada. El kernel expone los umbrales de las
ThinkPad, y un servicio `oneshot` los fija en cada arranque:

```sh
echo 75 > /sys/class/power_supply/BAT0/charge_control_start_threshold
echo 80 > /sys/class/power_supply/BAT0/charge_control_end_threshold
```

La primera lectura de vuelta dio números raros y no sabíamos si el
firmware lo respetaba. Poco después la batería se detuvo en 80 %, en
`Not charging`. Dos días más tarde marca 78 %.

## El adaptador que se desconectaba

Un minuto después de arrancar, la ThinkPad desapareció de la red. Lo primero
que sospechamos fue el calor: casi en reposo marcaba 76 °C, al arrancar subió
a 87 °C, y el sensor del ventilador de este modelo no se puede leer. Una
ThinkPad que se apaga por temperatura encajaba.

La pantalla dijo otra cosa. La máquina no se había reiniciado. El adaptador
USB se desconectaba y reconectaba solo, y al volver Linux lo reconocía
pero **no lo devolvía al puente `vmbr0`**. `nic0` y `vmbr0` quedaban
`DOWN` y Proxmox, sin red. El log del kernel de ese arranque:

```
r8152-cfgselector 3-1: USB disconnect, device number 2
r8152-cfgselector 3-1: USB disconnect, device number 3
r8152-cfgselector 3-1: USB disconnect, device number 4
...
```

**13 desconexiones en 26 minutos.**

El primer sospechoso fue el ahorro de energía del USB, la causa más citada
para los RTL8153 en Linux. Lo desactivamos desde la línea de arranque del
kernel: sin autosuspend y con el quirk `k` (sin Link Power Management) para
ese chip.

```
usbcore.autosuspend=-1 usbcore.quirks=0bda:8153:k
```

Siguió pasando: 3 desconexiones en los siguientes 4 minutos. Pero mientras
tanto pusimos una red de seguridad. `vigila-red` es un timer de systemd
que cada 15 segundos comprueba si el adaptador quedó fuera del puente y, si
es así, ejecuta `ifreload -a`:

```sh
n=/sys/class/net
if [ -e $n/nic0 ] && { [ "$(cat $n/nic0/operstate)" != "up" ] \
    || [ ! -e $n/vmbr0/brif/nic0 ] \
    || [ "$(cat $n/vmbr0/operstate)" != "up" ]; }; then
  logger -t vigila-red "nic0 fuera de vmbr0 o caida; ifreload -a"
  /usr/sbin/ifreload -a
fi
```

Con eso, cada caída pasó de "sin red hasta que alguien la reinicie" a unos
30 segundos. Las desconexiones eran limpias, sin un error antes: algo físico. Cambiamos el
adaptador al otro puerto USB:

| | Puerto 1 (`3-1`) | Puerto 2 (`3-2`) |
|---|---|---|
| Desconexiones | 13 en 26 min; 3 en 4 min con el ajuste USB | **0 en las 28 h siguientes** |
| Veces que actuó `vigila-red` | 3 | **0** |

Era el puerto. El ajuste del kernel y el vigilante se quedaron: no hacen
daño y cubren el caso de que vuelva a pasar.

## Vigilar la temperatura

El calor no fue la causa de la caída, pero las cifras eran altas para una
máquina en reposo. Le instalamos a la ThinkPad el mismo vigilante que ya
tenía la Mac. Corre cada minuto y lee la zona térmica `x86_pkg_temp`:

- más de **85 °C** durante 3 minutos: aviso por el sistema de
  notificaciones de Proxmox (como mucho uno por hora);
- más de **95 °C** durante 3 minutos: apagado ordenado;
- de vuelta bajo 75 °C: aviso de que volvió a lo normal.

Como la ThinkPad está en el cluster, recibió la configuración de
notificaciones de la Mac sin tocar nada, y sus avisos llegan al mismo
canal. En los mensajes, el ventilador aparece como `? rpm`.

## Mover lk3 a la ThinkPad

Con la red estable, movimos lk3 a la ThinkPad para que el cluster de
litek8s tuviera por fin servidores en dos máquinas físicas. No fue un clic.

**El snapshot.** lk3 tenía un snapshot (`limpio`) en `local-lvm`, y
Proxmox no migra en vivo un disco local con snapshots:

```
online storage migration not possible if non-replicated snapshot exists
```

Borramos el de lk3. lk1 y lk2 conservan el suyo.

**La CPU.** Las VMs usan `cpu: host`, es decir, ven la CPU real con todas
sus extensiones. Mover en vivo una VM de una Ivy Bridge a una Broadwell
deja corriendo un proceso que ya decidió qué instrucciones usar en la CPU
vieja. De la vieja a la nueva suele funcionar; al revés es lo que más
se cuelga, y no queríamos averiguarlo con un nodo de Raft. La migramos apagada:
40 GB en 6 minutos (117 MB/s, el límite del gigabit) y unos 10 minutos de
lk3 fuera. lk1 y lk2 sostuvieron el quórum mientras tanto. Para migrar en
vivo en el futuro habría que cambiarle la CPU a un modelo común, como
`x86-64-v2-AES`, a cambio de un reinicio.

**El cloud-init.** En pve2, lk3 no arrancaba. Su configuración apuntaba a
un snippet de cloud-init (`cicustom`) guardado en `hdd`, que solo existe en
la Mac. Solo servía para instalar paquetes en el primer arranque, así que
lo quitamos. Comprobamos que la VM no cambiaba: las claves SSH del host
seguían siendo las de su creación.

Volvió al cluster sola: `kubectl get nodes` la mostró `Ready`, y el
balanceador de la Mac la marcó como disponible. Entre la Mac y lk3 hay unos
1,1 ms de latencia, ahora por un cable de verdad.

**Los backups.** El backup nocturno de las 22:30 incluye las tres VMs y va
a `hdd`. Desde entonces, cada noche, la parte de pve2 falla:

```
could not activate storage 'hdd': storage 'hdd' is not available on node 'pve2'
```

lk1 y lk2 se respaldan bien; lk3 no. Quedan dos caminos: compartir el disco
de la Mac por NFS o sacar lk3 del trabajo. Sigue pendiente.

## Cómo quedó

```
MacBook Pro 2012 · pve · 2 votos      ThinkPad Yoga 12 · pve2 · 1 voto
├── lk1  (servidor litek8s)           └── lk3  (servidor litek8s)
├── lk2  (servidor litek8s)
├── litek8s lb  :6443
└── backups en hdd   (00:00 apagado · 07:00 encendido)
```

Lo que aprendimos de la ThinkPad cabe en tres líneas: un puerto
USB puede estar roto aunque el adaptador funcione, `cpu: host` ata una VM a
su generación de CPU, y no todas las laptops se despiertan solas.

Lo que todavía no habíamos pensado bien es el diagrama de arriba. Dos de los
tres servidores de litek8s viven en la máquina que se apaga cada noche a las
00:00, y la ThinkPad se queda despierta, sola, con lk3. Esa combinación tiene
su propio artículo en la parte 4.
