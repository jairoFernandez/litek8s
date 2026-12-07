---
title: "Dónde termina un contenedor: cuatro fronteras de la seguridad en Kubernetes"
description: "La seguridad en Kubernetes trata sobre quién escribe qué y quién lo lee después con más privilegios. Cuatro fallos corregidos en litek8s 0.2.27."
date: 2026-12-06
tags: [seguridad, kubernetes, node-agent, volúmenes]
docs: [auth, limitations, networking]
lang: es
translation: where-a-container-ends
---

La seguridad en Kubernetes se suele explicar por sus piezas grandes: RBAC,
Pod Security Standards, NetworkPolicy, Secrets. Importan, pero la mayoría
de los fallos reales viven en un sitio más pequeño: un punto donde algo con
**pocos privilegios escribe** un valor y algo con **muchos privilegios lo
lee después** y se fía de él.

Un contenedor escribe archivos. Un cliente de la API escribe objetos. El
agente del nodo, que corre como root, lee ambos. Cada frontera es una
pregunta: *¿puede lo que se escribió hacer que el lector privilegiado haga
algo que no debe?*

0.2.27 corrige cuatro sitios de litek8s donde la respuesta era sí. Ninguno
es nuevo en Kubernetes: los dos primeros los sufrió upstream en 2017.
Merece la pena recorrerlos porque muestran el patrón mejor que cualquier
checklist.

## 1. Una ruta no es una cosa

Un pod puede montar parte de un volumen con `subPath`:

```yaml
volumeMounts:
- name: data
  mountPath: /var/lib/app
  subPath: app
```

El agente del nodo lo convierte en un bind mount de `<volumen>/app`. El
volumen es un emptyDir o un volumen persistente, así que **los contenedores
del pod pueden escribir en él**. Uno de ellos puede cambiar `app` por un
symlink a `/`. El siguiente contenedor que monta el subPath le pide al
runtime que monte `<volumen>/app`, el kernel sigue el enlace y el
contenedor tiene el sistema de archivos raíz del nodo. Es el
[CVE-2017-1002101](https://github.com/kubernetes/kubernetes/issues/60813).

Comprobar la ruta antes no basta. Entre la comprobación y el montaje, otro
contenedor puede cambiar el directorio por un enlace. Una ruta es solo un
nombre, y los nombres se resuelven de nuevo cada vez que se usan.

La solución es dejar de pasar nombres. El agente ahora abre el subPath
componente a componente desde la raíz del volumen, con `O_NOFOLLOW`, y
rechaza `..` y cualquier symlink. Después monta **el descriptor de archivo
abierto** (`/proc/self/fd/N`) en un directorio intermedio en el que los
contenedores no pueden escribir, y le pasa ese a crun. Lo que se monta es
exactamente lo que se comprobó. El `chmod 0777` que hace escribibles los
volúmenes nuevos pasa por el mismo descriptor, así que ya no se puede
apuntar a `/etc`.

## 2. Solo lectura es solo lectura

Los volúmenes configMap, secret, downwardAPI y projected son archivos que
el agente escribe en el nodo y actualiza cuando cambia el objeto. En
Kubernetes siempre se montan en solo lectura, diga lo que diga `readOnly`.
Esa regla viene del
[CVE-2017-1002102](https://github.com/kubernetes/kubernetes/issues/60814):
un contenedor que puede escribir en el directorio puede plantar symlinks
que la siguiente actualización del kubelet sigue, y borrar archivos del
nodo.

litek8s solo forzaba la solo lectura en el token de la service account.
Todos los demás volúmenes de datos de la API se podían escribir desde
dentro del contenedor. Ahora los cuatro tipos son de solo lectura. Ninguna
aplicación debería notarlo: en Kubernetes real, escribir ahí siempre ha
fallado con "read-only file system".

## 3. Un objeto de la API también es una entrada

El proxy de servicios convierte Services y Endpoints en reglas de iptables,
algo así:

```
-A LITEK8S-SERVICES -d 10.43.0.20/32 -p tcp --dport 80 -j DNAT --to-destination 10.42.0.5:8080
```

La dirección del backend salía tal cual del objeto Endpoints y entraba
como texto en `iptables-restore`. RBAC decide quién puede escribir
Endpoints, y pueden muchos controladores y usuarios. Una dirección con un
salto de línea termina una regla y empieza otra, escrita por root, en todos
los nodos.

La lección es más vieja que Kubernetes: **parsear, no copiar**. Las
direcciones ahora se parsean como direcciones IP y se escriben a partir del
valor parseado. Los puertos tienen que estar entre 1 y 65535, y lo demás se
descarta. Un valor que pasó por un parser no puede llevar una segunda
regla.

## 4. Los archivos del servidor también son parte de la API

Un servidor litek8s guarda sus claves de firma en su directorio de datos:
`sa.key` firma todos los tokens de service account, y `tls.json` contiene
la semilla de la CA de clientes que firma el certificado del admin. Se
escribían con el umask por defecto, así que en la mayoría de los sistemas
**cualquier usuario local podía leerlas**. Con cualquiera de las dos, ese
usuario puede fabricar una credencial que el API server acepta como
cluster-admin. RBAC, la auditoría y la autenticación confían en estas
claves, así que quien puede leerlas se salta las tres.

Ahora se crean con `0600` desde el principio, no se escriben y luego se
hace `chmod`, que deja una ventana corta. Se reemplazan de forma atómica,
y los archivos que dejaron versiones anteriores se restringen al arrancar
el servidor.

## El patrón

Puestos uno al lado del otro:

| quién escribe | qué | quién lo lee, con qué privilegio |
|---|---|---|
| un contenedor | un symlink en su volumen | el agente, montando como root |
| un contenedor | archivos en un volumen de datos de la API | el agente, actualizando como root |
| un cliente de la API | una dirección de Endpoints | el proxy, escribiendo el firewall de root |
| cualquiera en el servidor | nada; lee una clave | el API server, que confía en ella del todo |

Los mismos hábitos cierran todos. Nombrar las fronteras en voz alta.
Resolver las rutas una sola vez, sin seguir enlaces, y seguir usando lo
que se resolvió. Hacer escribible solo lo que tiene que serlo. Parsear
cada valor que cruza una frontera. Tratar los archivos de claves como
parte de la API, porque lo son.

Nada de esto sustituye a RBAC ni a Pod Security. Esos deciden quién puede
escribir. Los hábitos de arriba deciden qué puede pasar todavía una vez
que alguien escribe.

Las correcciones están en 0.2.27, con tests para cada una. La del subPath
tiene un paso de montaje que solo se ejecuta en Linux, así que conviene
revisarla en tus propios nodos después de actualizar.
