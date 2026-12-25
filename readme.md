# must
Task runner in the spirt of **m** ake.  BTW written in r **ust** .

# Goal

```
# typical make style
target: dep
  shell line
  shell line
  
# multiple arg selection and pattern usage
target/{arg0}/{arg1}: file/of/${arg0}
  action >> ${arg1}
  
# plugins that report a timestamp via scheme://resource
docker://myapp:latest: Dockerfile src/
  docker build -t myapp:latest .

oci://ghcr.io/nkijak/myapp:v1.2: docker://myapp:latest
  docker tag myapp:latest ghcr.io/nkijak/myapp:v1.2
  docker push ghcr.io/nkijak/myapp:v1.2
```

## Plugins

Any target or dependency matching `<scheme>://<resource>` is resolved to an executable named `must-<scheme>` searched in order:

1. `.must/plugins/must-<scheme>` (repo-local)
2. `$XDG_CONFIG_HOME/must/plugins/must-<scheme>` (or `~/.config/must/plugins/must-<scheme>`)
3. `PATH`

`must` invokes the plugin as:

```sh
must-<scheme> <scheme> <resource>
```

Output contract:
- **Exit `0` + timestamp on stdout** (RFC 3339 or Unix epoch seconds) — resource exists at that timestamp
- **Exit `0` + empty stdout** — resource does not exist (always rebuild)
- **Non-zero exit** — error (surfaced from stderr instead of silently rebuilding)

Plain file and directory paths are resolved built-in (directories use the newest mtime of any file inside them).

### stretch
- [ ] simple make file compatability

## cli
list **real** targets
```
must -t
```

list seen plugins and their paths (reporting `no plugins found <path>` for empty plugin directories, `no plugins found on PATH` if none are on `PATH`, shadowed duplicates, and missing schemes referenced in the mustfile)
```
must -p
```

use specific file as grouped argument
```
must docker/run  # looks for docker.must and runs "run" task

must run         # looks for mustfile and runs "run" task
```

