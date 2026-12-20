# datalensctl

[English](README.md) · **Русский**

Храните дашборды [DataLens](https://datalens.tech) в Git.

## Что это

`datalensctl` — программа для командной строки. Она сохраняет датасеты, чарты и дашборды DataLens
в виде файлов и умеет загружать эти файлы обратно в DataLens.

## Зачем это нужно

DataLens редактируют вручную в браузере. Это удобно, но:

- не видно, что изменилось в дашборде и кто это изменил;
- сломанный боевой дашборд нельзя откатить;
- перенос дашборда из тестового пространства в боевое делается руками, и в нём легко ошибиться.

С `datalensctl` каждый дашборд — это набор файлов в Git. Изменение проходит через merge request,
его проверяют коллеги, а на прод его выкатывает пайплайн — так же, как обычный код.

## Как это работает

```text
правка в DataLens (dev)  →  pull в Git  →  review  →  plan  →  apply на прод
```

1. Вы правите дашборд в **dev**-воркбуке в браузере, как обычно.
2. `pull` сохраняет результат в файлы. Вы коммитите их и открываете merge request.
3. `plan` показывает, что изменится на **проде**. Пока ничего не меняется.
4. `apply` вносит ровно те изменения, которые были в плане.

## Установка

Docker:

```sh
docker run --rm -v "$PWD:/work" amanethes/datalensctl:0.2.0 datalensctl --help
```

Или скачайте бинарник для Linux или macOS на
[странице релизов](https://github.com/Amanetes/datalensctl/releases).

Или соберите из исходников:

```sh
cargo install --git https://github.com/Amanetes/datalensctl
```

## Быстрый старт

### 1. Создайте конфигурацию

В папке, где будут лежать дашборды (обычно внутри вашего Git-репозитория):

```sh
datalensctl init
```

Команда создаёт всё необходимое и никогда не перезаписывает существующие файлы:

```text
environments/
  dev.yml          # настройки окружения dev
workbooks/         # сюда будут сохраняться дашборды
.gitignore         # не пускает в Git локальный state, планы и .env
```

Остальные команды находят эту папку сами, если запускать их из неё или из любой вложенной папки, —
так же, как `git` находит свой репозиторий.

### 2. Опишите окружения

Окружение — это одно рабочее пространство DataLens: dev, прод и так далее. Каждое описывается
небольшим файлом в `environments/`. `init` их уже заполнил; обычно остаётся только добавить
подключение к базе данных в `bindings`:

```yaml
organizationId: ${DATALENS_ORGANIZATION_ID}
bindings:
  connection.clickhouse_main: DATALENS_DEV_CONNECTION_ID
```

`${NAME}` заменяется значением переменной окружения `NAME`, поэтому идентификаторы и секреты в Git
не попадают.

В `bindings` перечислено то, что различается между окружениями и чем программа не управляет, —
обычно это подключение к базе данных. Слева имя, под которым подключение упоминается в файлах,
справа — переменная с настоящим идентификатором этого подключения в данном окружении.

Новые окружения добавляются одной командой, например боевое:

```sh
datalensctl env add prod --bind connection.clickhouse_main=DATALENS_PROD_CONNECTION_ID
datalensctl env list
```

### 3. Задайте переменные

```sh
export DATALENS_ORGANIZATION_ID=...       # идентификатор организации
export DATALENS_DEV_CONNECTION_ID=...     # идентификатор подключения в dev
export DATALENS_IAM_TOKEN="$(yc iam create-token)"
```

Проверьте, что ничего не забыто. Команда печатает имена переменных, но никогда не их значения:

```sh
datalensctl env check dev
```

### 4. Импортируйте воркбук

Идентификатор воркбука — часть его адреса после `/workbooks/`.

```sh
datalensctl import --env dev --workbook-id <ID> \
  --target workbooks/sales --name sales
```

Файлы появятся в `workbooks/sales`. Закоммитьте их.

### 5. Сохраняйте дальнейшие правки

После того как вы что-то изменили в браузере:

```sh
datalensctl pull --env dev --workbook-id <ID> workbooks/sales
```

`git diff` покажет, что именно изменилось.

### 6. Выкатите на прод

```sh
datalensctl plan  --env prod --workbook-id <ID на проде> --out prod.plan.json workbooks/sales
datalensctl apply --env prod --workbook-id <ID на проде> --plan prod.plan.json workbooks/sales
```

`plan` печатает список: `+` создать, `~` обновить, `-` удалить, `=` без изменений, `!` конфликт.
`apply` откажется работать, если после создания плана файлы изменились.

## Команды

| Команда | Что делает | Меняет DataLens |
|---|---|---|
| `init` | Создаёт конфигурацию в папке | нет |
| `env list`, `env add`, `env check` | Показывает, создаёт и проверяет окружения | нет |
| `validate` | Проверяет, что файлы корректны | нет |
| `import` | Сохраняет существующий воркбук в файлы | нет |
| `import-collection` | Сохраняет все воркбуки коллекции | нет |
| `pull` | Обновляет файлы по состоянию DataLens | нет |
| `plan` | Показывает, что изменит `apply`, и сохраняет план | нет |
| `drift` | Показывает, расходится ли DataLens с файлами | нет |
| `apply` | Применяет сохранённый план | **да** |
| `embedding-secret`, `embed` | Ключи и ссылки приватного встраивания | **да** |

Параметры команды показывает `datalensctl <команда> --help`. Папка находится автоматически; чтобы
указать другую, используйте `--root <папка>` или переменную `DATALENSCTL_ROOT`.

Автодополнение: `datalensctl completions zsh` (а также `bash`, `fish`) печатает скрипт для вашей
оболочки.

## Настройки окружения

| Поле | Смысл | По умолчанию |
|---|---|---|
| `organizationId` | Идентификатор организации. Обязательное. | — |
| `collectionId` | Коллекция для `import-collection` | не задана |
| `endpoint` | Адрес API DataLens | `https://api.datalens.tech` |
| `tokenEnv` | Имя переменной с IAM-токеном | `DATALENS_IAM_TOKEN` |
| `bindings` | Имя в файлах → переменная с настоящим идентификатором | пусто |
| `state` | Где хранится state, см. ниже | локальный файл |

### State

Программа запоминает, какому объекту в DataLens соответствует каждый файл. Эта запись называется
**state**. У каждого окружения он свой.

По умолчанию это локальный файл `.datalens-state/<окружение>.json`. Для dev этого достаточно. Для
прода храните state в S3-совместимом хранилище, чтобы он был общим для пайплайна и коллег.
Можно сразу создать окружение таким:

```sh
datalensctl env add prod --bucket '${DATALENS_STATE_BUCKET}' \
  --endpoint-url https://storage.yandexcloud.net \
  --bind connection.clickhouse_main=DATALENS_PROD_CONNECTION_ID
```

или отредактировать раздел `state` в существующем файле:

```yaml
state:
  backend: s3
  bucket: ${DATALENS_STATE_BUCKET}
  key: datalens-state/{environment}.json
  endpointUrl: https://storage.yandexcloud.net
```

Ключи доступа берутся из обычных переменных `AWS_ACCESS_KEY_ID` и `AWS_SECRET_ACCESS_KEY`.
Два пайплайна не смогут затереть state друг друга: второй получит ошибку.

## Использование в CI

Пример для GitLab CI:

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

Указывайте тег версии, например `:0.1.0`, а не `:latest`: теги версий в этом репозитории
неизменяемы и всегда указывают на один и тот же образ. Для более строгой гарантии добавьте хэш:
`amanethes/datalensctl:0.1.0@sha256:…`.

Коды выхода: `0` — успех, `1` — ошибка, `2` — неверные аргументы, расхождения в `drift` или
конфликты в `plan`.

## Полезно знать

- **Секреты не попадают в Git.** Поля вроде `password` или `token` удаляются при импорте, а
  `validate` отклоняет файлы, в которых они есть.
- **Удаление — только явно.** `apply` удаляет объекты лишь с параметром `--allow-delete`.
- **Пустой state означает «ещё ничего не создано».** Не запускайте `apply` для окружения, где
  дашборды уже есть, а state нет: сначала импортируйте их.

## Разработка

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Релиз: обновите `version` в `Cargo.toml` и влейте изменение в `main`. Пайплайн сам создаст тег
`vX.Y.Z` и опубликует Docker-образ и бинарники. Ему нужны секреты репозитория `DOCKERHUB_USERNAME` и `DOCKERHUB_TOKEN`.

## Лицензия

MIT или Apache-2.0, на выбор.
