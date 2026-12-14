# AxioSozo Browser op mobiel

Twee zelfstandige native proefapps. iOS gebruikt SwiftUI met een UIKit-brug voor
WebKit. Android gebruikt Kotlin en Jetpack Compose met een AndroidView voor
WebView. Alleen de losse voorbeeldpagina in [shared](shared/garden.html) is
HTML. De navigatie, het formulier, de status en de illustraties zijn native.

## Lokale proef

Er is geen geschikt mobiel koppelcontract aangetroffen in de desktopcontracten.
Beide apps simuleren daarom AxioSozo Desktop in het geheugen. Ze lezen geen
desktopprofiel of geschiedenis en hebben geen account, server, apparaatdetectie,
sessiedeling, bediening op afstand of synchronisatie. De zichtbare democode is
een vaste testwaarde. Gebruik geen persoonlijke code.

| Stap | Verwacht resultaat op beide platforms |
| --- | --- |
| Start een nieuw proces | Lokale demo, Niet gekoppeld |
| Tik op Koppelen en annuleer | Het beginscherm blijft ontkoppeld |
| Voer 0000 in en bevestig | Een foutmelding in het formulier, opnieuw proberen kan |
| Voer 2468 in en bevestig | Het formulier sluit en Gekoppeld verschijnt |
| Open Voorbeeldpagina en ga terug | De lokale pagina De varentuin opent. De status blijft behouden |
| Tik op Ontkoppelen | Niet gekoppeld, opnieuw koppelen kan |

De pagina is onafhankelijk van koppelen te openen. Er draait geen JavaScript.
De ingebouwde illustratie en tekst hebben geen externe bestanden nodig.

## Webcomponenten

Gecontroleerd op 14 december 2026.

* **iOS** gebruikt [WKWebView](https://developer.apple.com/documentation/webkit/wkwebview)
  met een niet-persistente gegevensopslag en leestoegang tot het ene bestand.
  [App Review 2.5.6](https://developer.apple.com/app-store/review/guidelines/#software-requirements)
  schrijft WebKit voor bij webnavigatie. De afzonderlijke regelingen in de
  [EU](https://developer.apple.com/support/alternative-browser-engines/)
  en [Japan](https://developer.apple.com/support/alternative-browser-engines-jp/)
  vereisen specifieke toestemming en stellen eisen aan onder meer regio, appsoort
  en OS-versie. De proef vraagt die toestemming nergens aan.
* **Android** gebruikt de [Chromium-gebaseerde systeem-WebView](https://developer.android.com/develop/ui/views/layout/webapps/jetpack-webkit-overview).
  Voor een zelfstandig HTML-document ondersteunt Android
  [loadDataWithBaseURL](https://developer.android.com/develop/ui/views/layout/webapps/load-local-content#loaddatawithbaseurl).
  De app levert de inhoud uit de APK en bundelt geen eigen engine.

## Bouwen

Werk vanuit de repositoryroot in een eigen buildmap. De opdrachten installeren
niets op een apparaat. Gebruik een apart simulator- of emulatorprofiel voor UI-tests.
Stel op deze Mac eerst een eigen submap in op het externe bouwvolume.

```sh
export AXIOSOZO_BUILD_ROOT="/Volumes/AxioSozoBuild/mobile-$(uuidgen)"
```

### iOS

Xcode met iOS Simulator SDK en XcodeGen. Een geïnstalleerde simulatorruntime is
nodig om de app of UI-tests te starten. Minimumversie iOS 17.

```sh
check -t 600 dev-external python3 scripts/storage.py exec -- /bin/sh -ec '
  cd mobile/ios
  xcodegen generate
  xcodebuild -project AxioMobile.xcodeproj -scheme AxioMobile -configuration Debug \
    -destination "generic/platform=iOS Simulator" -derivedDataPath "$AXIOSOZO_BUILD_ROOT/ios" \
    CODE_SIGNING_ALLOWED=NO ARCHS=arm64 build-for-testing'
```

In Xcode voert Product → Test de logica- en UI-tests uit op de geselecteerde
iOS-simulator. Herhaal in licht en donker, met het schermtoetsenbord ingeschakeld.
Controleer ook de knop Gereed, terugvegen en de aanraakvlakken van ten minste
[44 × 44 pt](https://developer.apple.com/design/human-interface-guidelines/buttons).

### Android

Gebruik Gradle 9.7.1, JDK 21, Android SDK 36 en Build Tools 36.0.0.
De app gebruikt AGP 9.4.0 met ingebouwd Kotlin en de Compose-plugin 2.4.10.
Minimumversie API 28. Gebruik een beschikbare lokale Gradle-installatie.

```sh
export ANDROID_HOME="$HOME/Library/Android/sdk"
export ANDROID_USER_HOME="$AXIOSOZO_BUILD_ROOT/android-user"
export GRADLE_USER_HOME="$AXIOSOZO_BUILD_ROOT/gradle-home"
check -t 600 dev-external python3 scripts/storage.py exec -- \
  /Volumes/DevStorage/tools/gradle/gradle-9.7.1/bin/gradle -p mobile/android \
  --no-daemon --max-workers=3 :app:assembleDebug :app:testDebugUnitTest
```

Voor een offline build met reeds aanwezige afhankelijkheden kan Gradle een
alleen-lezen cache gebruiken via `GRADLE_RO_DEP_CACHE` en de optie `--offline`.
De debug-APK staat daarna in `android/app/build/outputs/apk/debug/`.
Controleer de systeemknop Terug, de pijl in de app, de actie Gereed en
[aanraakvlakken van 48 × 48 dp](https://developer.android.com/develop/ui/compose/accessibility/api-defaults).

## Resultaat van de eerste controle

* **Android** — Debug-APK gebouwd en gestart op een aparte Pixel 8-emulator,
  API 36. Zes JUnit-tests geslaagd. De stappen hierboven zijn doorlopen,
  inclusief opnieuw starten na koppelen, beide terugacties, licht en donker.
  Bij een dichtheid van 2,625 waren de hoofdknoppen 147 px hoog (56 dp).
  De dialoogacties en de terugknop waren 126 px hoog (48 dp). De testinvoermethode
  accepteerde cijfers en Enter. De overlap met een zichtbaar schermtoetsenbord
  is nog niet gecontroleerd.
* **iOS** — Xcode 27 bouwde de app en beide testdoelen voor de arm64-simulator.
  De vijf tests voor de democode, status en paginatoegang slaagden op macOS
  in een tijdelijke Swift-package met dezelfde bron- en testbestanden.
  Er was geen iOS-simulatorruntime. De schermbeelden komen van SwiftUI
  ImageRenderer op macOS met de inhoud van het hoofdscherm, vaste kleuren per
  modus en zonder de iOS-navigatie. De iOS-flow, WKWebView, het toetsenbord,
  terugnavigatie en de feitelijke aanraakvlakken zijn nog niet op iOS getest.
