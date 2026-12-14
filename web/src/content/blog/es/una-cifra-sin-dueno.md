---
title: "Una cifra sin dueño: medir el footprint en CI"
description: "Alguien preguntó si el control plane de 23 MiB seguía siendo cierto. No podíamos responder: el benchmark llevaba roto en silencio. Qué costó volver a medir."
date: 2026-12-13
tags: [benchmarks, ci, memory, k3s, build in public]
docs: [numbers, contributing]
lang: es
translation: a-number-with-no-owner
---

Alguien abrió un issue sobre plug-ins de snapshots y runtimes, y al final
preguntaba algo más simple: **¿esas cifras de memoria siguen siendo
ciertas?**

Pregunta justa. El README decía que el control plane en reposo ocupa
23 MiB. Esa cifra salía de `bench/run.sh`, corrido a mano en una máquina,
sobre el binario de la release **v0.2.1**. Cuando llegó la pregunta íbamos
por la 0.2.29 — veintiocho releases después, con un control plane HA,
observabilidad integrada, un overlay que relaya a través de NATs y un
servidor MCP, todo aterrizado desde entonces.

La respuesta honesta era: *no lo sabemos*. Una cifra publicada en una
landing, sin fecha y sin nada que la vuelva a comprobar, es una afirmación
sin dueño.

## El benchmark ya no funcionaba

Lo primero fue un workflow de GitHub Actions,
[`footprint.yml`](https://github.com/jairoFernandez/litek8s/blob/main/.github/workflows/footprint.yml):
en cada release publicada (además de semanalmente y a demanda) arranca dos
guests Ubuntu recién creados, de 2 vCPU y 1 GiB, bajo qemu+KVM, instala
litek8s en uno y un k3s mínimo en el otro, y los mira estar en reposo.

Su primera corrida falló:

```text
urllib.error.HTTPError: HTTP Error 401: Unauthorized
```

`bench/node/probe.py` —el arnés que crea un Deployment y cronometra el
primer pod Ready— hablaba con el API server sin credencial ninguna. Eso
estaba bien cuando se escribió. **La 0.2.12 encendió autenticación y
RBAC**, así que una petición anónima llega a `/healthz`, `/livez`,
`/readyz`, `/version` y `/cacerts`, y a nada más.

Es decir: el benchmark llevaba sin poder medir *ninguna* release desde la
0.2.12, y nadie se dio cuenta, porque nadie lo había corrido contra una. El
arreglo son cuatro líneas: leer el token de join del cluster desde su
directorio de datos y mandarlo como bearer token, para que el secreto no
pase nunca por una línea de comandos.

```python
TOKEN_FILE = os.environ.get("LITEK8S_TOKEN_FILE", "/var/lib/litek8s/apiserver/join-token")
...
if token:
    headers["Authorization"] = "Bearer " + token
```

`bench/report.py` también aprendió algo: una fase que muere a medio
escribir deja un JSON incompleto, y el reporte se caía con él en vez de
imprimir lo que sí midieron las demás fases.

## Qué mide ahora

La release 0.2.29 contra k3s v1.37.3+k3s1 con
`--disable=traefik,servicelb,metrics-server,local-storage`, 60 s para
asentarse y una ventana de 300 s, memoria en PSS:

| | **litek8s 0.2.29** | k3s mínimo | v0.2.1 (publicado) |
|---|---|---|---|
| Orquestador completo, en reposo, sin workloads | **28,4 MiB** | 637,5 MiB | 23,2 / 567 |
| Orquestador completo, 5 pods de nginx | **40,1 MiB** | 594,1 MiB | 33,5 / 579 |
| CPU en reposo, sin workloads | **0,09 %** | 2,94 % | 0,07 / 1,61 |
| Apply → primer pod Ready (mediana de 5) | **0,08 s** | 0,67 s | 0,08 / 0,76 |
| Disco tras instalar | **55,8 MiB** | 685,5 MiB | 47 / 438 |
| `write()` del control plane, ventana de 5 pods | **38 KiB/min** | 2.010 KiB/min | — |

Así que el titular pasa de 23 MiB a **28,4 MiB**, y de 24× más pequeño que
k3s a **22×**. Todas las cifras publicadas —README, docs, el sitio, la
página de [números](/es/docs/numbers/)— dicen ya 28.

## La explicación que nos gustaba, y por qué era falsa

La historia cómoda se escribía sola: la v0.2.1 no tenía ni autenticación ni
RBAC, así que la cifra vieja era barata porque hacía menos. Está claro que
verificar tokens y evaluar políticas cuesta memoria.

Pues no. La misma corrida con `--authorization-mode=AlwaysAllow`:

| | en reposo | 5 nginx |
|---|---|---|
| RBAC (por defecto) | 28,4 MiB | 40,1 MiB |
| AlwaysAllow | 28,3 MiB | 40,1 MiB |

Una décima de mebibyte, que es ruido. (Y no aísla TLS: el servidor lo monta
en cualquiera de los dos modos.) El crecimiento es del tipo aburrido: las
funciones que aterrizaron desde entonces, y el binario mismo, que pasó de
38,3 a 45,4 MiB. PSS cuenta las páginas de código que el proceso tocó de
verdad, así que un binario más grande mueve la cifra por sí solo, antes de
una sola reserva nueva de memoria.

Vale la pena decirlo claro porque la versión equivocada ya estaba escrita,
en la descripción de un pull request, antes de que volviera la corrida A/B.
Una hipótesis que te halaga es justo la que hay que ir a medir.

**k3s también creció**: de 567 a 637,5 MiB en reposo entre v1.36.5 y
v1.37.3. La proporción se movió menos que cualquiera de las dos cifras, lo
cual es otra pequeña lección sobre proporciones.

## Salvedades, donde están las cifras

Una ronda por celda, donde la tabla de la v0.2.1 juntaba tres rondas de
seis muestras. Una corrida de verificación con ventanas de 120 s dejó el
control plane en 28,2 MiB contra los 28,4 de esta, así que la memoria es
estable con una sola ronda; lo que pide más son los promedios de CPU. Las
corridas son runners de GitHub de 2 vCPU con virtualización anidada, no
hardware tranquilo.

Todo eso, con los artefactos crudos, vive en
[bench/RESULTS.md](https://github.com/jairoFernandez/litek8s/blob/main/bench/RESULTS.md)
junto a las cifras que matiza, y no en una nota al pie de una landing.

## 24 minutos de espera deliberada

El workflow tarda unos 27 minutos, y el primer instinto fue que algo iba
lento. La cronología dice otra cosa: cuatro ventanas de medición de 60 s de
asentamiento + 300 s de observación son 24 min 08 s del total, el 88 %. Dos
arranques de VM, dos instalaciones, diez corridas de time-to-ready y diez
despliegues son los otros 3 min 22 s.

Ahí no hay nada que optimizar. Medir un proceso en reposo es esperar
mientras está en reposo.

```bash
gh workflow run footprint -f litek8s=latest -f idle-seconds=300
```

## La otra cosa que salió de esos issues

Esa misma semana, un segundo desconocido reportó que
`imagePullPolicy: Always` se ignoraba después del primer pull: litek8s veía
la imagen en su store y no volvía a preguntarle al registry, así que un tag
movido no se movía nunca. La causa, de una línea, era una comprobación de
caché que respondía antes de consultar la política; lo interesante es que
el arreglo obvio produce un bloqueo, porque el propio pull vuelve a entrar
en la comprobación y el contenedor no sale nunca de `ContainerCreating`.
Hizo falta un guard por intento, y tres tests que fallan sin él —incluido
uno que se queda colgado si se quita el guard.

Dos desconocidos, una semana: uno encontró un bug, el otro descubrió que
estábamos citando una cifra que ya no podíamos reproducir. El segundo es de
esos issues que se contestan fácil con una frase y un enlace. Valía más que
eso.
