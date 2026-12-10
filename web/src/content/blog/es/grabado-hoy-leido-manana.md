---
title: "Grabado hoy, leído mañana: TLS post-cuántico en litek8s"
description: "Todas las conexiones TLS de un clúster litek8s usan ya el intercambio híbrido X25519MLKEM768: lo grabado hoy sigue a salvo de los ordenadores cuánticos."
date: 2026-12-10
tags: [seguridad, tls, post-cuántico, kubernetes]
docs: [auth, ha, multi-node]
series: post-quantum
lang: es
translation: recorded-today-read-tomorrow
---

Hoy nadie puede romper la criptografía de clave pública actual con un
ordenador cuántico. Eso no significa que el problema pueda esperar. Quien
grabe tu tráfico hoy puede guardarlo y descifrarlo cuando ese ordenador
exista. Se llama **capturar ahora, descifrar después**, y para todo lo que
tenga que seguir siendo secreto durante años es la amenaza que importa ya.

Un clúster de Kubernetes manda por la red muchos secretos de larga vida. El
token de join de un nodo, su contraseña de nodo, los tokens de
ServiceAccount y cada Secret que lee un cliente o replica un seguidor de
Raft viajan dentro de TLS. Hasta
[#58](https://github.com/jairoFernandez/litek8s/pull/58), todas esas
conexiones acordaban sus claves solo con X25519 o P-256.

## Primero el intercambio de claves, luego las firmas

TLS usa criptografía de clave pública para dos trabajos distintos, y un
ordenador cuántico los amenaza con plazos diferentes.

- **El intercambio de claves** (X25519, P-256) acuerda las claves que
  cifran la sesión. Si se rompe más adelante, cualquier grabación de esa
  sesión se puede leer. Ese es el problema de capturar ahora, y es urgente.
- **Las firmas** (certificados ECDSA y Ed25519, tokens ES256) prueban
  quién habla. Romperlas más adelante no sirve para las grabaciones
  antiguas: haría falta un ordenador cuántico *durante* el handshake para
  suplantar una identidad. Eso puede esperar a que el ecosistema acepte
  certificados post-cuánticos.

Así que el primer paso es el intercambio de claves, y solo hay que
cambiar un lado de la conexión: el servidor.

## X25519MLKEM768

La respuesta estándar es **X25519MLKEM768**. Es un híbrido: el cliente
envía una parte X25519 y una clave de encapsulado ML-KEM-768 (ML-KEM es el
KEM basado en retículos que el NIST estandarizó como FIPS 203), y la clave
de sesión se deriva de los dos secretos. Para leer la sesión, un atacante
tiene que romper **las dos** partes, la clásica y la post-cuántica. Si
aparece un fallo en el algoritmo nuevo, el resultado no queda más débil que
lo que teníamos.

Además es hacia donde va todo el mundo. Los navegadores y las CDN ya lo
usan por defecto. Go lo ofrece por defecto desde la 1.24, así que kubectl
1.33, client-go, Helm y Argo CD ya lo envían. Solo les faltaba un servidor
que lo aceptara.

## Qué cambió

litek8s usaba rustls con el proveedor criptográfico `ring`, y `ring` no
tiene ML-KEM. #58 cambia toda la pila TLS a **aws-lc-rs**: rustls,
tokio-rustls, rcgen y el código JWT que llamaba a `ring` directamente.
rustls se compila con `prefer-post-quantum`, así que X25519MLKEM768 va
primero en todas las configuraciones que crea litek8s, de servidor o de
cliente. `ring` ya no es una dependencia.

Eso cubre todas las conexiones TLS de un clúster:

| conexión | cliente | resultado |
|---|---|---|
| kubectl, Helm, Argo CD → API server | Go 1.24+ | X25519MLKEM768 |
| agente del nodo → servidor (join, conexión del agente) | litek8s | X25519MLKEM768 |
| Raft entre servidores HA | litek8s | X25519MLKEM768 |
| `wget` de busybox en un init container | busybox | X25519, como antes |

## La trampa del arreglo para busybox

La última fila necesitó un arreglo propio. El cliente TLS de busybox pone
P-256 primero, y su código P-256 en x86_64 envía key shares inválidos.
rustls elige **el primer grupo de la lista del cliente** que el servidor
soporta, así que un cliente busybox fallaba el handshake. El arreglo
antiguo era una segunda configuración de servidor con X25519 como único
grupo, usada con cualquier cliente que ofreciera X25519.

Todos los clientes Go ofrecen también X25519, así que tras el cambio de
proveedor kubectl habría ido a esa configuración solo-X25519 y se habría
quedado en lo clásico. Nada habría fallado: simplemente nunca se habría
elegido el híbrido. El arreglo: esa configuración ahora ofrece
`[X25519MLKEM768, X25519]`. Un cliente que pone el híbrido primero (Go,
litek8s) obtiene el híbrido. busybox, que nunca lo ofrece, sigue con
X25519.

Un test fija ese comportamiento: un cliente que lista los grupos como Go
tiene que obtener X25519MLKEM768, uno como busybox tiene que obtener X25519
y uno que solo ofrece P-256 tiene que obtener P-256.

## Compruébalo tú

kubectl no muestra el grupo que negoció, pero unas líneas de Go sí, con los
mismos valores por defecto que usa kubectl (ponlo en un módulo con `go
1.24` o posterior en su `go.mod`):

```go
package main

import (
	"crypto/tls"
	"fmt"
	"os"
)

func main() {
	c, err := tls.Dial("tcp", os.Args[1], &tls.Config{InsecureSkipVerify: true})
	if err != nil {
		panic(err)
	}
	defer c.Close()
	s := c.ConnectionState()
	fmt.Println(tls.VersionName(s.Version), s.CurveID)
}
```

Contra un servidor de main imprime `TLS 1.3 X25519MLKEM768`. Con
`GODEBUG=tlsmlkem=0` vuelve a `TLS 1.3 X25519`, que es lo que usaban todas
las conexiones antes.

## Actualizar

Las claves que ya tiene un servidor las creó `ring`: la clave de firma de
las ServiceAccounts (`sa.key`) y las claves de la CA de servicio y de
clientes (`tls.json`). Son PKCS#8 estándar y aws-lc-rs las carga sin
cambios. Las firmas también se verifican en los dos sentidos: un token
firmado por un servidor actualizado lo acepta uno que todavía no lo está, y
al revés. Así que un plano de control HA se puede actualizar servidor a
servidor, como siempre.

El coste es una dependencia en C. aws-lc-rs compila AWS-LC, así que hace
falta un compilador de C, pero `ring` ya lo necesitaba, y el build estático
de release con musl en Alpine lo compila con las herramientas que ya
instala.

## Qué sigue siendo clásico

- **Las firmas.** Certificados y tokens siguen en ECDSA y Ed25519 hasta que
  los clientes que tienen que aceptarlos soporten ML-DSA. Como se explicó
  arriba, eso no expone las grabaciones antiguas.
- **El overlay entre nodos.** El tráfico entre pods de distintos nodos va
  por WireGuard, no por TLS, y el handshake de WireGuard es Curve25519. Es
  la [siguiente parte](/es/blog/una-clave-por-cada-par/), y depende de
  esta: las nuevas claves del overlay viajan por estas conexiones.
- **SSH.** `litek8s install --ssh` usa tu propio OpenSSH. Desde la 9.0 ya
  negocia por defecto un intercambio híbrido post-cuántico, siempre que los
  dos extremos sean así de recientes.
