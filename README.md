# <img src="assets/icon.png" width="40" alt=""> Sonzeira

Player de música e podcasts para Android e computador, escrito em Rust com
[egui](https://github.com/emilk/egui). Busca, toca, baixa e organiza, sem conta e
sem anúncios. Favoritas, playlists e downloads ficam só no aparelho.

**[Baixar a última versão](https://github.com/Invalided33/sonzeira/releases/latest)**

<p align="center">
  <a href="docs/demo.mp4"><img src="docs/demo.webp" width="300" alt="Da busca à página do artista, ao player com letra e fila, e a um podcast que continua de onde parou"></a>
</p>

<p align="center"><sub>Gravado no app, sem cortes. Toque para abrir em mp4.</sub></p>

| Início | Busca | Artista | Podcast |
|:---:|:---:|:---:|:---:|
| <img src="docs/inicio.webp" width="170" alt="Início"> | <img src="docs/busca.webp" width="170" alt="Busca"> | <img src="docs/artista.webp" width="170" alt="Página de um artista"> | <img src="docs/podcast.webp" width="170" alt="Página de um podcast"> |
| **Biblioteca** | **Player** | **Letra** | **A seguir** |
| <img src="docs/biblioteca.webp" width="170" alt="Biblioteca"> | <img src="docs/player.webp" width="170" alt="Player"> | <img src="docs/letra.webp" width="170" alt="Letra"> | <img src="docs/fila.webp" width="170" alt="A seguir"> |

![A versão para computador](docs/desktop.webp)

## O que faz

- Mostra lançamentos, podcasts e músicas em alta.
- Busca músicas, vídeos, artistas, álbuns, podcasts e episódios.
- Abre a página de cada artista, com as mais tocadas, álbuns, singles, clipes,
  shows e artistas parecidos.
- Abre a página de cada podcast. Um episódio continua de onde você parou e emenda
  no seguinte. Os que você já ouviu aparecem em outra cor.
- Segue artistas, canais e podcasts, que ficam numa aba da Biblioteca.
- Toca a faixa inteira no melhor áudio que o YouTube oferece sem conta Premium.
- Continua com uma rádio a partir da música escolhida.
- Avança e volta na barra do player, mesmo no que ainda não baixou.
- Acompanha a letra. Tocar num verso leva a música até ele.
- Mostra as próximas músicas, para escolher, adiantar ou remover.
- Guarda favoritas e playlists, e baixa músicas com a letra para ouvir sem internet.
- Encontra uma música nas favoritas e nos downloads, sem ligar para acentos.
- Toca com a tela apagada, com controles na notificação e na tela de bloqueio.
- Atualiza a si mesmo.

## Instalar

**Android 8 ou mais novo:** baixe `Sonzeira.apk`, abra e autorize a instalação
quando o Android pedir.

**Windows 64 bits:** baixe `Sonzeira-windows-x64.exe` para uma pasta sua, como
Documentos, e abra. O arquivo não tem assinatura digital, por isso o Windows pode
avisar que não conhece o autor. O app abre maximizado. <kbd>F11</kbd> põe em tela cheia
ou sai dela, e ele volta a abrir como ficou.

**Linux e macOS:** devem funcionar [compilando](#compilar), mas não foram testados.

### Atualizar

O botão <kbd>⟳</kbd> no alto do Início procura uma versão nova. No computador ele
fica no fim da barra lateral. O app também procura ao abrir, e o botão vira "Atualizar"
quando encontra. Um toque baixa e instala, e a biblioteca continua no lugar. Na
primeira vez, o Android pede autorização para o Sonzeira instalar apps. Ele também
fecha o app para trocar a versão. Depois é só abrir de novo.

## Como funciona

### Busca

O app pergunta ao YouTube por músicas e por vídeos ao mesmo tempo, no idioma do
aparelho, e alterna as duas respostas na lista. Depois pergunta ao YouTube Music o que
é cada resultado. Ele responde com um tipo, e só esse tipo decide onde o resultado
aparece:

| Tipo no YouTube Music | O que é | Onde aparece |
|---|---|---|
| `ATV` | música lançada | Músicas |
| `OMV` | clipe | Músicas |
| `OFFICIAL_SOURCE_MUSIC` | outro vídeo oficial, como um show inteiro | Músicas |
| `PODCAST_EPISODE` | episódio de podcast | Podcasts |
| os demais | envios de outras pessoas | Vídeos |

Duração e palavras do título não contam. O que o YouTube Music não consegue tocar
fica fora da lista. Artistas, álbuns, podcasts e episódios vêm de buscas próprias
dele, feitas ao mesmo tempo. O Deezer só entra quando o YouTube não responde. O
código está em [`src/search.rs`](src/search.rs).

### Artistas, álbuns e podcasts

Uma página do YouTube Music chega como uma lista de prateleiras. Cada uma traz o
título, a forma (lista, grade ou fila lateral), os itens e o endereço de onde
continua. Cada item diz o que é, de quem é e para onde leva. O app desenha o que
recebe: não escolhe as prateleiras nem limita quantos itens há, e o resto de uma
lista longa chega antes de a pessoa alcançar o fim. O leitor está em
[`src/youtube/page.rs`](src/youtube/page.rs) e o desenho em
[`src/app/shelves.rs`](src/app/shelves.rs).

Os episódios tocam na ordem em que a página do podcast os mostra. Um episódio
aberto de outro lugar, como a busca, segue a ordem da playlist do programa, que às
vezes é a contrária.

O app guarda onde a pessoa está em cada episódio. Os que não acabaram ficam em
"Continuar ouvindo", no Início. O X de cada um só o tira dali: ele não conta como
ouvido e continua do mesmo ponto se tocar de novo. Conta como ouvido o episódio que
tocou até o fim e o que a pessoa marcou no menu. Nada mais decide isso, nem ter parado
perto do fim. Os ouvidos aparecem em outra cor em todas as listas.

### Áudio

O áudio vem do YouTube. Um resultado da busca já é uma gravação exata. Os
lançamentos e as músicas em alta do Início vêm do Deezer, que só fornece nomes,
capas e listas. Essas faixas precisam ser encontradas antes, por artista, título,
versão e duração.

O melhor formato é Opus, com cerca de 130 kbps e 48 kHz (itag 251). O app prefere a
gravação original a dublagens e à variante com a dinâmica comprimida. Algumas
gravações só existem em AAC, e tocam do mesmo jeito.

A transferência fica cerca de meio minuto à frente do que toca. Avançar leva a
transferência direto ao novo ponto. Uma conexão que cai é retomada por até dois
minutos, também na troca entre Wi-Fi e dados móveis.

A duração não tem limite. O app guarda na memória até 64 MB da gravação, cerca de
uma hora, e busca de novo o que passou disso se a pessoa voltar. Um download vai
direto para o disco.

As letras vêm do [LRCLIB](https://lrclib.net/docs), que recebe título, artista,
álbum e duração da música. Os tempos só são usados quando a duração bate, com até
três segundos de diferença.

### Biblioteca

Favoritas, playlists e o resto ficam num arquivo JSON. A cada mudança, o app
escreve um arquivo novo, espera o disco confirmar e só então ele toma o lugar do
antigo. Se o aparelho desligar no meio, fica a versão de antes ou a nova, nunca um
pedaço ([`src/storage.rs`](src/storage.rs)).

### Desempenho

Tocar música deve gastar pouca bateria. Quatro coisas cuidam disso:

- **Pacotes inteiros.** O decodificador enche uma fila de um segundo e dorme até
  metade dela tocar. O som passa por ela em blocos, nunca amostra por amostra.
- **SIMD.** O que precisa olhar cada amostra ou cada pixel usa
  [`std::simd`](https://doc.rust-lang.org/std/simd): o volume, a junção dos dois
  canais e a troca da taxa de amostragem ([`src/simd.rs`](src/simd.rs)), e a cor
  principal das capas ([`src/cover.rs`](src/cover.rs)). O mesmo código vira NEON no
  celular e SSE no computador.
- **Tela parada.** A interface só é desenhada de novo quando algo nela muda, e monta
  só o que está à vista.
- **Sem cópias à toa.** Uma música está em vários lugares ao mesmo tempo: na lista, na
  fila, no player, na biblioteca. Na memória ela é uma só
  ([`src/models.rs`](src/models.rs)). O Clippy recusa clones que sobram, e um teste
  percorre as telas e falha se alguma copiar uma música.

| Num Ryzen 7 5700X3D | Laço comum | `std::simd` |
|---|---|---|
| Volume, 20 ms de som | 715 ns | 187 ns |
| Junção dos canais, 20 ms de som | 170 ns | 130 ns |
| Filtro da taxa de amostragem, cada amostra | 82 ns | 22 ns |

O que mais pesa é decodificar, e as bibliotecas que fazem isso já têm o próprio
SIMD. Nesse computador, um segundo de música leva 2 ms em Opus e 0,5 ms em AAC.
`cargo bench` repete as medições.

### Redes que o YouTube recusa

Em alguns endereços, muitas vezes o Wi-Fi de casa, o YouTube responde
`LOGIN_REQUIRED` a toda música. O app tenta estes caminhos em ordem e lembra qual
funcionou, por 30 minutos ou até o aparelho trocar de rede ([`src/source.rs`](src/source.rs)):

1. **TCP**, como qualquer cliente HTTPS.
2. **HTTP/3** ([`src/http3.rs`](src/http3.rs)). Em dezembro de 2026 o YouTube
   aceitava por QUIC o que recusava por TCP no mesmo endereço.
3. **Um túnel WireGuard** até o Cloudflare WARP ([`src/tunnel.rs`](src/tunnel.rs)).
   Roda dentro do app, sem root nem `VpnService`, e não afeta outros apps. Fica
   desligado até a pessoa aceitar os termos da Cloudflare, no escudo ao lado do botão
   de atualizar.

Outra recusa é a da busca, que o YouTube nega por um tempo (`403` ou `429`) a um
endereço que perguntou demais. A busca, as páginas e a rádio então vão direto ao túnel,
se ele estiver ligado, e só voltam a perguntar pela rede em uso depois do mesmo prazo.
Insistir faria a recusa durar mais. Com o túnel desligado, o app diz que o YouTube
bloqueou a rede e oferece ligá-lo.

Os desvios dependem do que o YouTube aceita, e isso pode mudar.

### Atualização

Cada versão publicada leva um `latest.json` com o número da versão, o tamanho e o
SHA-256 de cada arquivo. O app lê esse arquivo pelo endereço fixo da última versão,
que não tem o limite de consultas por hora da API do GitHub. Ele confere o que baixou
e entrega ao instalador do Android, que só aceita um APK assinado com a mesma chave.
No Windows, o app troca o próprio arquivo e abre de novo. O código está em
[`src/updater.rs`](src/updater.rs).

## Compilar

O projeto usa [`std::simd`](https://doc.rust-lang.org/std/simd), que só existe no
Rust nightly. O `rust-toolchain.toml` fixa a versão, e o
[rustup](https://rustup.rs) a instala sozinho na primeira vez.

### Computador

Precisa de rustup, CMake e Ninja.

```bash
cargo run --release
```

### Android

O script foi feito para o Git Bash no Windows. Precisa do Android SDK com um NDK e
build-tools 35 ou mais novas, JDK 17, CMake, Ninja, Python 3 e cargo-apk2. Ele procura
o SDK em `ANDROID_HOME`, ou em `C:\Android\sdk`, e usa o NDK mais novo que encontrar
lá. `ANDROID_NDK_ROOT` escolhe outro. O testado é o 27.3.13750724.

```bash
cargo install cargo-apk2
bash scripts/build-android.sh      # target/release/apk/esound-rs.apk
```

Na primeira vez o script cria uma chave em `release.keystore` e a senha em
`signing.env`. Os dois ficam fora do Git. Guarde uma cópia deles: o Android só
atualiza um app com outro assinado pela mesma chave.

### Publicar uma versão

1. Mude `version` no `Cargo.toml` e descreva a versão no `CHANGELOG.md`.
2. Faça commit e push.
3. Rode `bash scripts/release.sh`.

O script compila o APK e o `.exe`, escreve o `latest.json` e cria a release. Num fork,
troque também `repository` no `Cargo.toml`: é lá que o app procura atualizações.

## Código

```
src/
  app.rs          telas, miniplayer, diálogos e estado
  app/            prateleiras, páginas de artistas e podcasts, player em tela
                  cheia, busca na biblioteca e testes da interface
  engine.rs       tarefas de rede e disco, e os eventos para a interface
  search.rs       o que a busca mostra
  youtube.rs      YouTube e YouTube Music: busca, tipos, rádio e áudio
  youtube/        leitura das páginas e listas do YouTube Music
  deezer.rs       lançamentos, músicas em alta e a busca de reserva
  lyrics.rs       letras do LRCLIB e textos dos episódios
  queue.rs        fila e rádio
  source.rs       origem do áudio, caminhos de rede e transferência
  http3.rs        pedidos por HTTP/3
  tunnel.rs       WireGuard dentro do app
  audio.rs        decodificação
  audio/          mudança da taxa de amostragem, e AAC que toca enquanto baixa
  player.rs       reprodução: fila do decodificador, posição, pausa e volume
  player/         saída de som de cada sistema e foco de áudio
  simd.rs         os cálculos feitos em cada amostra do som
  cover.rs        capas: o tamanho, os pixels e a cor principal
  media_session/  notificação, tela de bloqueio e instalador do Android
  storage.rs      biblioteca em disco
  updater.rs      atualização
java/             atividade e serviço que o Android exige em Java
scripts/          compilar, publicar e testar no aparelho
```

O pacote Android `com.esound.rs` e o crate `esound-rs` guardam o primeiro nome do
projeto. Com outro, uma atualização seria instalada como um segundo app, vazio.

## Testar

```bash
cargo test --lib                            # inclui a interface, sem janela nem rede
cargo clippy --all-targets --all-features   # erros comuns e clones que sobram
cargo run --example smoke                   # catálogo e busca de verdade
cargo run --example smoke -- "evidências"   # o que a busca lista
cargo run --example radio -- J7p4bzqLvCw    # rádio de um vídeo
cargo run --example youtube                 # do catálogo ao áudio decodificado
cargo run --example youtube -- --network    # como o YouTube trata esta rede
cargo bench                                 # som, capas e o buffer da rede
SONG=musica.webm cargo bench -- song        # decodificar um arquivo seu
```

Com uma música tocando num emulador, estes medem se ela segue com a tela apagada e
se volta depois de uma ligação:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/test-screen-off.ps1 -Serial emulator-5554
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/test-audio-focus.ps1 -Serial emulator-5554
```

## Avisos

Projeto independente e educativo, sem ligação com YouTube, Google, Deezer, LRCLIB,
Cloudflare ou eSound. Quem usa responde pelos termos desses serviços. Músicas,
capas e letras pertencem a seus donos.

## Licença

Faça o que quiser com este projeto: usar, copiar, mudar, vender. Não precisa pedir
nem citar ninguém. A licença é a [0BSD](LICENSE), que também diz que não há
garantia nenhuma.

Ela vale para o que é daqui. O que vem de outros guarda a própria licença: a fonte
Fira Sans (SIL OFL) e os ícones Phosphor (MIT), com os textos em [`assets/`](assets),
e as bibliotecas em Rust. Quase todas são MIT, Apache ou BSD. Duas são MPL 2.0,
[Symphonia](https://github.com/pdeljanov/Symphonia) e
[option-ext](https://github.com/soc/option-ext): quem mudar os arquivos delas e
distribuir o resultado precisa publicar essas mudanças.
`cargo tree -f '{p} {l}'` lista todas.
