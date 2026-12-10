---
title: "Una clave por cada par: WireGuard post-cuántico entre nodos"
description: "El tráfico entre pods de distintos nodos de litek8s mezcla ya una clave precompartida en cada handshake de WireGuard: sus grabaciones siguen siendo secretas."
date: 2026-12-10
tags: [seguridad, wireguard, post-cuántico, redes]
docs: [networking, multi-node, ha]
series: post-quantum
lang: es
translation: a-key-for-every-pair
---

La [primera parte](/es/blog/grabado-hoy-leido-manana/) hizo que todas las
conexiones TLS de un clúster litek8s usaran un intercambio de claves
híbrido post-cuántico. Eso protege la API y los agentes. No protege el
tráfico entre pods de nodos distintos, que va por un overlay de WireGuard y
no usa TLS en absoluto.

Ese tráfico suele ser el más expuesto. Un nodo de casa que habla con uno en
la nube lo manda por Internet, en UDP, a la vista de cualquiera que esté
en el camino. El handshake de WireGuard es Noise IK con Curve25519, así que
una grabación suya es justo lo que un futuro ordenador cuántico podría
descifrar. [#59](https://github.com/jairoFernandez/litek8s/pull/59) cierra
ese hueco.

## WireGuard ya tiene el hueco

WireGuard se diseñó pensando en esto. Además de los dos pares de claves
Curve25519, cada peer puede tener una **clave precompartida** (preshared
key) de 32 bytes, que se mezcla en la derivación de claves del handshake.
Con una clave precompartida secreta, romper Curve25519 ya no basta para
obtener las claves de sesión. El paper de WireGuard la presenta como la
forma de añadir resistencia post-cuántica.

Lo difícil no es poner la clave: es hacer llegar el mismo secreto a los
dos extremos sin mandarlo por algo que un ordenador cuántico pueda romper.
Rosenpass lo resuelve con un intercambio de claves post-cuántico propio,
que ejecuta un demonio aparte. litek8s no lo necesita, porque ya tiene un
canal post-cuántico hasta cada nodo: la conexión del agente de la primera
parte.

## Una clave por par, derivada

El servidor calcula la clave de cada par de nodos; no la guarda:

```
psk(a, b) = seed("wireguard-psk/" + menor(clave_a, clave_b) + "/" + mayor(clave_a, clave_b))
```

`seed` hace un hash del propósito junto con la clave de firma de las
ServiceAccounts del clúster, el mismo secreto del que ya se deriva la CA de
clientes. Ordenar las dos claves públicas de WireGuard hace que el
resultado sea simétrico. Derivar la clave en vez de generarla y guardarla
tiene tres propiedades útiles:

- **Los dos lados coinciden.** El nodo *a* preguntando por *b* y *b*
  preguntando por *a* obtienen la misma clave.
- **Todos los servidores coinciden.** Los servidores HA comparten la clave
  de firma (un servidor que se une la recibe), así que agentes conectados a
  servidores distintos reciben la misma clave para su par. No hay nada que
  replicar por Raft.
- **Cada par es distinto.** La clave depende de las dos claves públicas. Un
  nodo que vuelve a unirse con una clave de WireGuard nueva recibe también
  claves precompartidas nuevas.

La clave llega al agente en la lista de peers que el servidor ya le envía
(`NodePeer.presharedKey`), por la conexión del agente. El agente la fija
por netlink con `WGPEER_A_PRESHARED_KEY`. La lista también se guarda en
disco para que un agente que se reinicia pueda restaurar la malla antes de
volver a hablar con el servidor. Ese fichero ahora contiene secretos, así
que se escribe con permisos `0600`.

## La regla que importa: los dos o ninguno

Una clave precompartida en un lado del par y no en el otro rompe ese par:
los dos extremos derivan claves distintas y todos los handshakes fallan.
Durante un rolling upgrade, eso es exactamente lo que pasaría entre un nodo
actualizado y otro que todavía no lo está.

Por eso la clave es opcional por nodo y solo se usa cuando los dos nodos
la aceptan:

1. Un agente que entiende las claves precompartidas lo dice en su `Hello`,
   con la feature `wireguard-psk`.
2. En cada conexión, el servidor pone la anotación
   `litek8s.dev/wireguard-psk` del Node de acuerdo con ella. Si un agente
   antiguo sustituye a uno nuevo, el servidor quita la anotación.
3. Un par solo recibe clave cuando **los dos** Nodes llevan la anotación.
   Si no, el agente fija 32 bytes a cero, que es como se le dice al kernel
   que no hay clave.

Cambiar la anotación cambia el Node, y un Node que cambia ya hace que el
servidor envíe listas de peers nuevas a todos los agentes. Los dos extremos
de un par cambian casi a la vez, y el cambio no corta el tráfico: cambiar
la clave precompartida de un peer deja su sesión actual funcionando, y la
clave nueva se usa desde el siguiente handshake, que WireGuard hace cada
dos minutos mientras hay tráfico.

Para ver qué nodos aceptan clave:

```sh
kubectl get nodes -o custom-columns='NAME:.metadata.name,PSK:.metadata.annotations.litek8s\.dev/wireguard-psk'
```

## Relays

Los nodos detrás de dos NAT que no pueden alcanzarse
[pasan por un relay](/es/blog/home-lab-a-traves-de-nats/). El tráfico de
*a* a *b* cruza entonces dos saltos de WireGuard, *a* → relay y relay →
*b*. Cada salto es un par en sí mismo, con su propia clave. El relay
descifra y vuelve a cifrar, como antes; solo que ahora lo hace con sesiones
resistentes a ordenadores cuánticos en los dos lados.

## Cómo se comprobó

Hay tests unitarios para cada capa. El mensaje netlink lleva la clave, o
ceros cuando no hay. Una clave mal formada se trata como ninguna. Un cambio
de clave actualiza solo ese peer y conserva el endpoint que WireGuard
aprendió. Un test del protocolo real del agente conecta agentes con y sin
la feature y comprueba cuatro cosas:

- solo reciben clave los pares en los que los dos nodos la aceptan;
- los dos lados ven la misma clave, y cada par tiene la suya;
- la clave se mantiene tras una reconexión;
- cuando un agente sin la feature sustituye al de un nodo, los dos extremos
  de sus pares dejan de usar la clave.

Después, con kernels reales: un clúster de desarrollo de tres nodos con el
guest de la VM compilado desde la rama. Los tres Nodes llevan
`wireguard-psk=true`, y cada agente informa de los seis sentidos de los
tres pares como `direct`, con latencias de 1 a 2 ms medidas por el overlay.
Con claves distintas, los handshakes fallarían y los peers saldrían
`unreachable`.

## Qué no hace

- **Rotar.** Las claves salen de la clave de firma del clúster. Si esa
  clave se filtrara algún día, y alguien tuviera además un ordenador
  cuántico y grabaciones antiguas, podría leerlas. Esa clave de firma ya
  emite todos los tokens de ServiceAccount, así que es el secreto raíz del
  clúster de todas formas. La rotación puede llegar más adelante si el
  modelo de amenazas lo pide.
- **Ocultar nada al servidor.** El servidor puede calcular la clave de
  cualquier par. Ya se le confía todo lo del clúster, así que esto no da a
  un atacante nada que no pudiera sacarle ya.

Con las dos partes, una grabación del tráfico de un clúster litek8s, ya
sean llamadas a la API, conexiones de agentes, Raft o tráfico entre pods de
distintos nodos, sigue siendo secreta incluso después de que caigan
Curve25519 y P-256.
