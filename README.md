# Soda × Vodka

**Soda × Vodka** — неофициальная сборка для запуска Xbox Series-версии GTA VI на ПК с Windows x64. В основе лежит [Soda](https://github.com/thehexieoss/soda) — слой совместимости, который позволяет игре использовать графику, звук и устройства ввода компьютера. В этой сборке к Soda добавлены лаунчер и управление из [Vodka](https://github.com/skuza-oss/vodka), экспериментальный DLSS 5 и чит-меню [Kerosene](https://github.com/ACDevkit/Kerosene) с русским переводом.

**Понадобится своя распакованная копия игры** с файлом `game_scarlett_master.exe`. В архиве нет игры, сохранений и готового кэша шейдеров. Отдельно устанавливать Soda, Vodka или Kerosene не нужно.

## Скачать SV.7 · Soda 1.1.4

Выберите **один** ZIP для Windows x64.

| Что у вас установлено | Какой архив скачать | Куда распаковать |
| --- | --- | --- |
| Устанавливаю впервые или перехожу с другой сборки | **[FULL — полная сборка](https://github.com/Iwakishirokoshu/soda-s-vodkoy/releases/download/v1.1.4-sv.7/Soda-Vodka-Windows-FULL.zip)** | В новую пустую папку |
| Уже пользуюсь Soda × Vodka SV.5 или SV.6 | **[UPDATE — обновление](https://github.com/Iwakishirokoshu/soda-s-vodkoy/releases/download/v1.1.4-sv.7/Soda-Vodka-Windows-UPDATE.zip)** | В папку с `START.cmd`, с заменой файлов |

[Страница релиза](https://github.com/Iwakishirokoshu/soda-s-vodkoy/releases/latest) · [Все версии](https://github.com/Iwakishirokoshu/soda-s-vodkoy/releases)

> **Kerosene и ViceHook включены по умолчанию.** Они загружаются в процесс игры и предназначены для сюжетного режима офлайн. Если чит-меню не нужно, перед запуском игры откройте вкладку **Моды** и выключите **Kerosene.asi**. Если другие моды не используют **ViceHook.dll**, его тоже можно выключить.

## Первый запуск

1. Распакуйте FULL целиком. Откройте папку `Soda-Vodka` и запустите `START.cmd`.
2. В лаунчере выберите папку игры, в которой находится `game_scarlett_master.exe`. Если переносите сохранения из другой сборки, сначала сделайте резервную копию и укажите прежний каталог данных.
3. Выберите настройки графики. Для DLSS откройте **Система → Компоненты** и установите компоненты NVIDIA через интернет. Для запуска без них выберите FSR.
4. Нажмите **Играть**. При первом запуске или после обновления игра может временно замедляться, пока создаётся кэш шейдеров.

## Обновление с SV.5 или SV.6

1. Закройте игру и лаунчер. Сохраните резервную копию сохранений и собственных модов.
2. Если раньше отключали Kerosene или ViceHook, перенесите имеющиеся файлы `Kerosene.asi.disabled` и `ViceHook.dll.disabled` из `bin/mods` в резервную папку за пределами сборки. Иначе лаунчер увидит две копии одного мода.
3. Распакуйте UPDATE рядом с существующим `START.cmd`. Подтвердите замену файлов. Архив сохраняет ваши настройки и язык Kerosene.
4. Откройте лаунчер и проверьте вкладку **Моды**. Обновление устанавливает активные копии Kerosene и ViceHook. Если вы их отключали, выключите их снова до запуска игры.

## Где что настраивать

| Где | Что можно сделать |
| --- | --- |
| **Лаунчер** | Выбрать папку игры, настроить графику, управление мышью, клавиатурой и геймпадом, включить или отключить моды. |
| **F10** в игре | Открыть меню Soda, изменить графику и назначение кнопок, проверить работу генерации кадров. |
| **F4** в сюжетном режиме | Открыть Kerosene, например для телепортации, выбора транспорта или смены одежды персонажа. |

В FULL для Kerosene выбран русский язык. Если после обновления меню открывается на английском, выберите **F4 → Settings → Language → Русский** и перезапустите игру.

### DLSS 5 и генерация кадров

- **DLSS 5** — экспериментальная обработка изображения из Vodka. В лаунчере или в **F10 → Масштабирование** выберите стиль Default, Natural или Cinematic. Интенсивность регулирует силу эффекта.
- **Генерация кадров DLSS-G** добавляет промежуточные кадры. Она настраивается отдельно и зависит от видеокарты и установленных компонентов. Выбранное значение ×3 само по себе не подтверждает работу генерации. При использовании Streamline проверьте фактический множитель в поле `shown` в F10.
- **Глубина резкости** управляет размытием вне фокуса. После изменения этой настройки перезапустите игру.

## Если что-то не работает

- **F4 не открывает меню.** Закройте игру. На вкладке **Моды** проверьте, разрешены ли нативные моды и включены ли `ViceHook.dll` и `Kerosene.asi`. Проверьте, нет ли их копий в других папках модов. [Инструкция по Kerosene](docs/kerosene-ru.md).
- **Игра не запускается.** Проверьте путь к игре и попробуйте запуск с отключёнными модами. Подробности запуска можно найти в `bin/logs/launcher.log`. [Диагностика сбоев](docs/troubleshooting-and-crashes.md).
- **Ошибка повторяется.** [Создайте обращение](https://github.com/Iwakishirokoshu/soda-s-vodkoy/issues) и укажите версию сборки, видеокарту, драйвер и шаги для повторения ошибки. Перед публикацией проверьте логи на наличие личных данных.

Для SV.7 проверены целостность архивов и обновление копий SV.5 и SV.6. Работа этой сборки в игре пока не проверена.

## Сборка и документация

- [Сборка лаунчера и ядра на Windows](docs/soda-launcher-ru.md)
- [Управление](docs/controls-and-input.md) · [Переменные окружения](docs/environment-variables.md) · [Устройство проекта](docs/architecture.md)
- [Исходная документация Soda 1.1.4 и результаты замеров](https://github.com/thehexieoss/soda/blob/v1.1.4/README.md) · [Экспериментальный запуск Soda через Proton](docs/linux.md)

## Авторы и лицензия

Сборка основана на [Soda](https://github.com/thehexieoss/soda) и [LarpCity](https://github.com/larpcity/larp). Лаунчер, управление, Neural Rendering и часть графических оптимизаций перенесены из [Vodka](https://github.com/skuza-oss/vodka). За Kerosene спасибо [ACDevkit и участникам проекта](https://github.com/ACDevkit/Kerosene). В архив включены лицензии Kerosene и ViceHook.

Спасибо Swaizhd за [Ray Reconstruction](https://github.com/larpcity/larp/pull/930), авторам [параллельного вывода кадров Streamline](https://github.com/larpcity/larp/pull/4020), участникам [DropItLikeItsHot](https://github.com/RicerBoy/DropItLikeItsHot) за оптимизации текстур и отсечения объектов и всем, кто участвовал в разработке и тестировании.

<details>
<summary>Проекты и участники сообщества</summary>

- **CNF** — исходная версия [`larp`](https://github.com/larpcity/larp/tree/stock-original) на коммите `1c2a608` (`GPL-3.0-or-later`).
- **[VIctory](https://github.com/Marvisak/VIctory)** от Marvisak и сообщества (`GPL-3.0-or-later`).
- **[Darner](https://github.com/tyr0nsur/Darner)** и участники проекта (`GPL-3.0-or-later`) за поддержку DualSense HID, подсказки кнопок, `nv-profile`, HDR10, экспозицию, исправления AMD, звук телефона, управление камерой мышью и удержание кнопки Z-ROX.
- **[XCL](https://github.com/ivall/xcl)** от ivall и участников проекта (`GPL-2.0-only`) как образец поведения.

### Участники и сопровождающие

- **Проверка кода, графика, шейдеры, память и стабильность** — `@vanya890`, `@ZerefDragnee1l`, `@Kal0s-design`, `@weidana678-star`, `@snakeed`, `@erdtreefaithful`, `@yyc160`, `@kadiratesdev`, `@ambrosia-works`, `@Lakanya`, `@smacket-dev`, `@prikhi`, `@SteamEngineAmur`, `@ExzoTikStyle`, `@unluckiestly`, `@mikakod`, `@az1111mb`, `@HolyRoses`, `@DriifterSelf`, `@Logan1h`, `@iws322112`, `@rtho782`, `@kirksw`, `@talfour`, `@Sans0001010`, `@owsware`, `@Bud-Open`, **Mitto** (`drawn-pipelines.txt` удержание часто используемых PSO в памяти).
- **Отладка AMD RDNA, Live-Quads и форки сообщества** — `@Dyll-Dot`, `@Skilletz-ttv`, `@Spo7ty`, `@iceboerg00` (`larp-amd`), `@Bov3rs` (`larp-amd`), `@Zelbrad` (`VIda-LARP`), `@StormicK` (`larp-amd-linux`), `@MrStuffnStuff` ([`MrStuffnStuff/larp-amd-linux`](https://github.com/MrStuffnStuff/larp-amd-linux)).
- **Linux / SteamOS / Proton** — `@cadae`, `@r32601366`.
- **Управление, ввод, широкие экраны, интерфейс и перевод** — `@greedtv92`, `@IndianStalker`, `@Kassadd`, `@860776819`, `@Logard0`, `@Lynat1k`, `@Wraithstalker90`, `@H-Bole`, `@Magn-coder`, `@SheppardX`, `@Omnicrash`, `@compl3xity1337`.
- **Модераторы Fluxer** — **Xinsys** (`Xinsys#6772`) и **NotPecunia** (`9soqko#7988`).

</details>

Сборка распространяется по лицензии [GPL-3.0-or-later](LICENSE). Для сторонних компонентов действуют их собственные лицензии. Проект не связан с разработчиком или издателем игры.
