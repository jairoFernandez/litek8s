---
title: "Una MacBook Pro de 2012 como servidor: Proxmox y un cluster HA de litek8s"
description: "Una MacBook de 2012 con Proxmox, tres VMs de 1 GB y un cluster litek8s con Raft. Lo que funcionó, lo que no y lo que nos enseñó un CPU Ivy Bridge."
date: 2026-12-23
lang: es
translation: a-2012-macbook-as-a-server
series: homelab
tags: [home lab, proxmox, alta disponibilidad, raft]
docs: [clusters, ha, ui]
draft: true
---

La máquina era una MacBook Pro de 13" de mediados de 2012 con macOS
Catalina 10.15.8, demasiado viejo para Homebrew, para Lima y para
`litek8s dev`. Tenía 16 GB de RAM, un SSD GIGABYTE de 512 GB y un disco
duro Apple de 500 GB. La queríamos para algo que un
cluster de desarrollo en el portátil no puede simular: instalar por SSH
de verdad, WireGuard entre máquinas, Raft con tres servidores, y apagar
un nodo para ver qué pasa.

Esta es la primera parte de una serie sobre ese homelab. Aquí va el
servidor. La segunda parte suma una ThinkPad como segundo nodo físico.

## Lo que había

| | | para un servidor |
|---|---|---|
| CPU | i5-3210M, 2 núcleos / 4 hilos, VT-x | sin VT-d: no hay passthrough PCI |
| RAM | 16 GB | de sobra |
| discos | SSD SATA 512 GB + HDD 500 GB | sistema y VMs en el SSD, backups en el HDD |
| red | Ethernet Broadcom, Wi-Fi BCM4331 | el Wi-Fi no tiene driver libre: cable |
| chip T2 | no | Linux se instala sin pelear |

Con dos núcleos, lo sensato parecía Linux directo y un solo nodo. Elegimos
**Proxmox con tres VMs** de todas formas. Lo que queríamos probar era un
cluster de varias máquinas, y Proxmox da máquinas separadas, cada una con
su kernel y su red, y además snapshots: rompes algo y vuelves atrás en
segundos. El costo es que las VMs se reparten 4 hilos de 2012.

## Instalar Proxmox en una Mac

Rufus solo existe en Windows, y Proxmox pide copiar la ISO tal cual, así
que la USB se grabó con `dd` desde otra Mac:

```bash
diskutil unmountDisk /dev/disk4
sudo dd if=proxmox-ve_9.3-1.iso of=/dev/rdisk4 bs=4m status=progress
```

Arrancar desde la USB costó varios intentos. Hay que mantener `alt ⌥`
**antes** de pulsar el botón de encendido, con la Mac apagada del todo, y
elegir **EFI Boot**, el ícono naranja. Una entrada llamada
"Mantenimiento" no es la USB. En el instalador hay dos discos, y es fácil
equivocarse: `/dev/sda` es el HDD de Apple y `/dev/sdb`, el GIGABYTE, es
el SSD.

Después, por SSH:

- repos `no-subscription` y `apt full-upgrade`;
- `HandleLidSwitch=ignore` en logind, para cerrar la tapa sin suspender;
- `consoleblank=60`, para que la pantalla se apague al minuto;
- el HDD en ext4, montado en `/mnt/hdd` con `nofail` y agregado como
  storage `hdd` para backups, ISOs y snippets.

## Tres VMs desde una plantilla

Una plantilla con la imagen cloud de Debian 13, y tres clones enlazados
con IP fija:

```bash
qm create 9000 --name debian13-tpl --cpu host --cores 2 --memory 4096 --balloon 0 \
  --net0 virtio,bridge=vmbr0 --scsihw virtio-scsi-single --agent enabled=1
qm set 9000 --scsi0 local-lvm:0,import-from=/mnt/hdd/images/debian-13-genericcloud-amd64.qcow2
qm set 9000 --ide2 local-lvm:cloudinit --boot order=scsi0 --ciuser lk --sshkeys /root/mac.pub
qm template 9000

for n in 1 2 3; do id=$((100+n))
  qm clone 9000 $id --name lk$n --full 0
  qm set $id --ipconfig0 ip=192.168.0.14$n/24,gw=192.168.0.1 --onboot 1
  qm start $id
done
```

Un snippet de cloud-init instala lo que litek8s necesita en cada nodo:
`crun`, `wireguard-tools` y el agente de QEMU. Son VMs y no contenedores
LXC porque litek8s corre sus propios contenedores con crun y cgroup v2, y
dentro de un LXC eso es un contenedor dentro de otro.

## El cluster, en un archivo

```yaml
apiVersion: litek8s.dev/v1
kind: Cluster
metadata: {name: homelab}
servers:
  - {ssh: lk1, nodeIp: 192.168.0.141}
  - {ssh: lk2, nodeIp: 192.168.0.142}
  - {ssh: lk3, nodeIp: 192.168.0.143}
```

```bash
litek8s cluster apply -f ~/homelab/cluster.yaml
kubectl --context homelab get nodes
```

Tres servidores con Raft, los tres `Ready`. Un nginx de tres réplicas puso
una en cada nodo y el NodePort respondió 200 en las tres IPs. Entre tener
SSH en el host y tener el cluster respondiendo pasaron unos ocho minutos.

Las VMs empezaron con 2 vCPU y 4 GB. Medido sin aplicaciones, cada nodo
usaba unos 350 MiB y el proceso de litek8s unos 44 MiB. Las bajamos a
**1 vCPU y 1 GB**, de una en una para no perder nunca el quórum, y quedaron
en unos 230 MiB de 967. En la Mac caben unos diez nodos así. El límite
real es la CPU.

## Una sola dirección para kubectl

kubectl conoce un servidor por cluster. Si ese servidor era lk1 y lk1 se
caía, el cluster seguía vivo pero el portátil no lo veía. litek8s trae un
balanceador en el mismo binario, y lo pusimos en el host de Proxmox:

```bash
litek8s lb --listen 0.0.0.0:6443 --https-check \
  --server https://192.168.0.141:6443 \
  --server https://192.168.0.142:6443 \
  --server https://192.168.0.143:6443
```

Pasa conexiones TCP enteras, sin descifrarlas, a un servidor cuyo
`/readyz` responde. Ponerlo en el host no crea un punto de fallo nuevo,
porque las tres VMs viven ahí de todas formas. Lo probamos parando el API
server de lk1, que era el líder. El balanceador lo marcó `not ready`, Raft
eligió a lk2 y `kubectl get nodes` siguió respondiendo.

El certificado del API server no incluye la IP del host, así que el
kubeconfig valida con `tls-server-name: kubernetes.default.svc`. Aquí hay
dos trampas: `kubectl config set-cluster --server=…` borra ese campo sin
avisar, y `litek8s cluster apply` devuelve el contexto a la IP de lk1.
Las dos terminan en `x509: certificate is valid for 127.0.0.1, ::1,
10.43.0.1`.

## De noche, apagada

La Mac debía apagarse a las 00:00 y encenderse a las 07:00. Probamos
tres formas:

| intento | resultado |
|---|---|
| suspender con alarma (`rtcwake -m mem`) | no despertó sola, y al despertarla a mano el Ethernet quedó caído |
| apagar con alarma RTC (`rtcwake -m off`) | se apagó y volvió sola 3 minutos después |
| Wake-on-LAN tras ese apagado | cuatro paquetes, dos broadcasts y dos puertos: nada |

Funcionó la segunda, con `rtc_cmos.use_acpi_alarm=1` en el kernel. Lo
añadimos antes de la prueba, así que no sabemos si hacía falta. Un timer
de systemd a las 00:00 corre esto:

```sh
wake=$(date -d "07:00" +%s)
[ "$wake" -le "$(date +%s)" ] && wake=$(date -d "tomorrow 07:00" +%s)
backup_en_curso() { ps -eo args= | grep -q '^task UPID:[^ ]*:vzdump:'; }
i=0; while backup_en_curso && [ $i -lt 60 ]; do sleep 60; i=$((i+1)); done
exec /usr/sbin/rtcwake -m off -t "$wake"
```

La espera es por el backup de las 22:30, que copia las tres VMs al HDD en
modo snapshot (unos 90 s en total, unos 350 MB por VM, se guardan los
últimos 7). Primero usamos `pgrep -f ":vzdump:"`, pero también encontraba
el propio shell que lo ejecutaba por SSH y siempre veía un backup en
curso. Al apagarse, Proxmox para las VMs en orden; al encenderse vuelven
solas por `onboot` y el cluster queda `Ready`.

El HDD es un disco de portátil que estaciona el cabezal para ahorrar
energía. Llevaba 191.737 ciclos de carga, así que quedó con
`hdparm -B 254`, fijado en `/etc/hdparm.conf`.

## Avisos que lleguen de verdad

Un script revisa la temperatura de la CPU cada minuto. Si pasa de 85 °C
durante 3 minutos, avisa como mucho una vez por hora. Si pasa de 95 °C,
apaga la Mac. Los avisos van por el sistema de notificaciones de Proxmox,
y así el mismo canal sirve para los backups. Por el camino aprendimos
varias cosas:

- El correo directo de Proxmox a Gmail rebota (`5.7.1`). Gmail no acepta
  correo enviado desde una IP de casa. Lo cambiamos por un webhook a
  Telegram.
- Las cabeceras HTTP solo aceptan ASCII, y un `°C` en el título rompía el
  envío. El título va dentro del cuerpo JSON.
- Algunos envíos fallaban con `timeout: global` tras un rato sin enviar
  nada. El worker reutilizaba conexiones keep-alive que el NAT del router
  ya había cerrado. Con `Connection: close` dejaron de fallar.
- Proxmox no avisa cuando un nodo sale del cluster. Eso lo hace otro
  script, que se calla entre 23:50 y 07:15.

## El binario que no arrancaba

Para probar un arreglo de litek8s antes de publicarlo, instalamos en lk1
el binario Linux que compila el CI. lk1 entró en un bucle de reinicios
por `SIGILL`. Ese build traía aws-lc compilado con `shrx`, una
instrucción BMI2, y BMI2 llegó con Haswell, un año después de este Ivy
Bridge. `cluster apply` se detuvo en el primer servidor que falló, así que
lk2 y lk3 nunca se tocaron y el cluster no perdió el quórum. Volvimos a
poner en lk1 el binario anterior, copiado de lk2.

Desde entonces, un commit sin publicar se prueba compilándolo como lo
hace el workflow de release, con musl, en un contenedor `amd64`:

```bash
docker run --rm --platform linux/amd64 -v "$PWD":/work:ro -w /work \
  -e CARGO_TARGET_DIR=/target -v /tmp/musl-target:/target rust:1.90-alpine \
  sh -c 'apk add -q musl-dev gcc g++ make perl && cargo build --release --locked'
litek8s cluster apply -f ~/homelab/cluster.yaml --binary /tmp/musl-target/release/litek8s
```

En OrbStack tarda unos 10 minutos.

## Y una tablet de monitor

Había también una tablet Lenovo con Android 13 y Termux, sin root.
`unshare -Ur` falla y `/sys/fs/cgroup` no se puede leer, así que no puede
correr contenedores ni ser un nodo. El binario `linux-aarch64` de litek8s
sí corre en Termux, y eso basta para usarla de monitor:

```bash
alias monitor="litek8s ui --context homelab --mouse"
```

Con `--mouse`, tocar la pantalla funciona como un clic y deslizar, como
la rueda. El kubeconfig de la tablet solo trae el cluster `homelab`, con
permisos `600`. Es un certificado de administrador: si la tablet se
pierde, hay que revocarlo.

## Lo que no resuelve

Las tres VMs viven en la misma Mac. El cluster aguanta que se caiga una
VM, pero no que se caiga la Mac. Para eso hace falta otra máquina física,
y ese es el tema de la segunda parte: una ThinkPad con un adaptador USB
que se desconecta solo, una pila de CMOS gastada, y un cluster de Proxmox
de dos nodos donde uno vale por dos votos.
