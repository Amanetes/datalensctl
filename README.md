# datalensctl

**English** · [Русский](README.ru.md)

Keep your [DataLens](https://datalens.tech) dashboards in Git.

## What it is

`datalensctl` is a command-line tool. It saves DataLens datasets, charts and dashboards as files,
and it can push those files back to DataLens.

## Why you need it

DataLens is edited by hand in the browser. That is convenient, but:

- nobody sees what changed in a dashboard and who changed it;
- a broken production dashboard cannot be rolled back;
- copying a dashboard from a test workspace to production is manual work and easy to get wrong.

With `datalensctl` every dashboard is a set of files in Git. A change goes through a merge request,
gets reviewed, and is applied to production by a pipeline, the same way as code.

## How it works

```text
edit in DataLens (dev)  →  pull into Git  →  review  →  plan  →  apply to production
```

1. You edit a dashboard in your **dev** workbook, in the browser, as usual.
2. `pull` saves the result into files. You commit them and open a merge request.
3. `plan` shows what would change in **production**. Nothing is changed yet.
4. `apply` makes exactly the changes from the plan.

## Install

Docker:

```sh
docker run --rm -v "$PWD:/work" amanethes/datalensctl:0.2.0 datalensctl --help
```

Or download a binary for Linux or macOS from the
[releases page](https://github.com/Amanetes/datalensctl/releases).

Or build from source:

```sh
cargo install --git https://github.com/Amanetes/datalensctl
```

## Quick start

### 1. Create the configuration

In the folder where the dashboards will live (usually inside your Git repository):

```sh
datalensctl init
```

It creates everything that is needed and never overwrites existing files:

```text
environments/
  dev.yml          # settings of the dev environment
workbooks/         # the dashboards will be saved here
.gitignore         # keeps local state, plans and .env out of Git
```

All other commands find this folder on their own when you run them from it or from any folder
inside it, the same way `git` finds its repository.

### 2. Describe your environments

An environment is one DataLens workspace: dev, production and so on. Each one is a small file in
`environments/`. `init` has already filled them in; usually you only need to add your database
connection to `bindings`:

```yaml
organizationId: ${DATALENS_ORGANIZATION_ID}
bindings:
  connection.clickhouse_main: DATALENS_DEV_CONNECTION_ID
```

`${NAME}` is replaced with the environment variable `NAME`, so no IDs or secrets are stored in Git.

`bindings` lists things that differ between environments and are not managed by the tool, usually
the database connection. On the left is the name used in the files, on the right is the variable
that holds the real ID of that connection in this environment.

More environments are added with one command, for example production:

```sh
datalensctl env add prod --bind connection.clickhouse_main=DATALENS_PROD_CONNECTION_ID
datalensctl env list
```

### 3. Set the variables

```sh
export DATALENS_ORGANIZATION_ID=...       # your organization ID
export DATALENS_DEV_CONNECTION_ID=...     # ID of the connection in dev
export DATALENS_IAM_TOKEN="$(yc iam create-token)"
```

Check that nothing is missing. The command prints the names of the variables, never their values:

```sh
datalensctl env check dev
```

### 4. Import a workbook

The workbook ID is the part of its address after `/workbooks/`.

```sh
datalensctl import --env dev --workbook-id <ID> \
  --target workbooks/sales --name sales
```

The files appear in `workbooks/sales`. Commit them.

### 5. Save later changes

After you edit something in the browser:

```sh
datalensctl pull --env dev --workbook-id <ID> workbooks/sales
```

`git diff` now shows exactly what changed.

### 6. Roll out to production

```sh
datalensctl plan  --env prod --workbook-id <PROD ID> --out prod.plan.json workbooks/sales
datalensctl apply --env prod --workbook-id <PROD ID> --plan prod.plan.json workbooks/sales
```

`plan` prints a list: `+` create, `~` update, `-` delete, `=` no change, `!` conflict.
`apply` refuses to run if the files changed after the plan was made.

## Commands

| Command | What it does | Changes DataLens |
|---|---|---|
| `init` | Creates the configuration in a folder | no |
| `env list`, `env add`, `env check` | Shows, creates and checks environments | no |
| `validate` | Checks that the files are correct | no |
| `import` | Saves an existing workbook into files | no |
| `import-collection` | Saves every workbook of a collection | no |
| `pull` | Updates the files from DataLens | no |
| `plan` | Shows what `apply` would change and saves the plan | no |
| `drift` | Shows whether DataLens differs from the files | no |
| `apply` | Applies a saved plan | **yes** |
| `embedding-secret`, `embed` | Manage private embedding keys and links | **yes** |

Run `datalensctl <command> --help` for the options. The folder is found automatically; to point at
another one, use `--root <dir>` or the `DATALENSCTL_ROOT` variable.

Shell completion: `datalensctl completions zsh` (also `bash`, `fish`) prints a script for your shell.

## Environment settings

| Field | Meaning | Default |
|---|---|---|
| `organizationId` | Organization ID. Required. | — |
| `collectionId` | Collection for `import-collection` | not set |
| `endpoint` | DataLens API address | `https://api.datalens.tech` |
| `tokenEnv` | Name of the variable with the IAM token | `DATALENS_IAM_TOKEN` |
| `bindings` | Name in files → variable with the real ID | empty |
| `state` | Where the state is stored, see below | local file |

### State

The tool remembers which file corresponds to which object in DataLens. This record is called
**state**. Every environment has its own.

By default it is a local file, `.datalens-state/<environment>.json`. That is fine for dev. For
production, keep it in S3-compatible storage so that the pipeline and your teammates share it.
Either create the environment that way:

```sh
datalensctl env add prod --bucket '${DATALENS_STATE_BUCKET}' \
  --endpoint-url https://storage.yandexcloud.net \
  --bind connection.clickhouse_main=DATALENS_PROD_CONNECTION_ID
```

or edit the `state` section of an existing file:

```yaml
state:
  backend: s3
  bucket: ${DATALENS_STATE_BUCKET}
  key: datalens-state/{environment}.json
  endpointUrl: https://storage.yandexcloud.net
```

The credentials come from the usual `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` variables.
Two pipelines cannot overwrite each other's state: the second one gets an error.

## Use in CI

GitLab CI example:

```yaml
.datalens:
  image: amanethes/datalensctl:0.2.0

datalens:validate:
  extends: .datalens
  script:
    - datalensctl --root datalens validate

datalens:plan:
  extends: .datalens
  script:
    - datalensctl --root datalens plan --env prod --workbook-id "$WORKBOOK_ID" --out prod.plan.json "$SELECTION"
  artifacts:
    paths: [prod.plan.json]

datalens:apply:
  extends: .datalens
  needs: [{job: "datalens:plan", artifacts: true}]
  when: manual
  script:
    - datalensctl --root datalens apply --env prod --workbook-id "$WORKBOOK_ID" --plan prod.plan.json "$SELECTION"
```

Use a version tag such as `:0.1.0`, not `:latest`: version tags in this repository are immutable
and always point to the same image. For a stricter guarantee, add the digest:
`amanethes/datalensctl:0.1.0@sha256:…`.

Exit codes: `0` success, `1` error, `2` wrong arguments, differences found by `drift`, or conflicts
found by `plan`.

## Good to know

- **Secrets stay out of Git.** Fields such as `password` or `token` are removed on import, and
  `validate` rejects files that contain them.
- **Deleting is explicit.** `apply` deletes objects only with `--allow-delete`.
- **An empty state means "nothing exists yet".** Do not run `apply` against an environment that
  already has the dashboards but no state: import them first.

## Development

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

To release: update `version` in `Cargo.toml` and merge into `main`. The pipeline creates the tag
`vX.Y.Z` and publishes the Docker image and the binaries. It needs the repository secrets `DOCKERHUB_USERNAME` and
`DOCKERHUB_TOKEN`.

## License

MIT or Apache-2.0, at your option.
