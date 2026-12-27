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
- Toca com a tela apagada, com controles na notificação e na tela de bloqueio. Tocar na
  notificação abre o player.
- No Windows, continua com a janela fechada, nos ícones ocultos ao lado do relógio.
- Fala português, inglês, espanhol, francês, alemão e italiano.
- Atualiza a si mesmo.

## Instalar

**Android 8 ou mais novo:** baixe `Sonzeira.apk`, abra e autorize a instalação
quando o Android pedir. Num Galaxy, o Bloqueador automático impede isso enquanto estiver
ligado. Ele fica em Configurações → Segurança e privacidade.

**Windows 64 bits:** baixe `Sonzeira-windows-x64.exe` para uma pasta sua, como
Documentos, e abra. O arquivo não tem assinatura digital, por isso o Windows pode
avisar que não conhece o autor. O app abre maximizado. <kbd>F11</kbd> põe em tela cheia
ou sai dela, e ele volta a abrir como ficou.

Fechar a janela só a esconde: a música continua, e o app fica nos ícones ocultos, ao lado
do relógio. Um clique no ícone traz a janela de volta. O botão direito mostra os controles
e **Sair**, que encerra o app. Para o ícone ficar sempre à vista, arraste-o para a barra
de tarefas ou ligue-o em Configurações → Personalização → Barra de tarefas.

**Linux e macOS:** devem funcionar [compilando](#compilar). O código passa no compilador
para os dois, mas o app ainda não foi aberto neles.

### Atualizar

O botão <kbd>⟳</kbd> no alto do Início procura uma versão nova. No computador ele
fica no fim da barra lateral. O app também procura ao abrir. Quando encontra, o botão
vira "Atualizar" e o app já baixa a versão nova, de uns 6 MB, para o toque só precisar
instalar. Pelos dados móveis, ele espera o toque para baixar. A biblioteca continua no
lugar.

**Windows:** o app fecha, e a versão nova abre em seguida.

**Android:** na primeira vez, o app abre a tela em que você o autoriza a instalar, e volta
assim que você liga a opção. No Android 8 e no 11, ele não pode voltar sozinho: aperte
voltar, e ele continua de onde estava. Do Android 12 em diante, o toque em "Atualizar"
então basta. Os anteriores pedem uma confirmação a cada vez. O sistema fecha o app para
trocar a versão. No Android 17, e até o 9, ele abre de novo sozinho. Do 10 ao 16, o
Android não deixa um app se abrir por conta própria, e um aviso no alto da tela leva de
volta a ele.

## Como funciona

### Busca

O app pergunta ao YouTube por músicas e por vídeos ao mesmo tempo, no idioma do
app, e alterna as duas respostas na lista. Depois pergunta ao YouTube Music o que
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

### Idiomas

O app fala português, inglês, espanhol, francês, alemão e italiano. Ele segue o idioma do
sistema até a pessoa escolher outro no botão ao lado do escudo. Todos os textos ficam no
programa ([`src/language.rs`](src/language.rs)), e ele não compila se faltar algum num
idioma. Os que o Android mostra com o app fechado estão em `res/values-…`.

Para acrescentar um idioma, copie um arquivo de `src/language/`, traduza e ponha o nome
dele nas listas de `src/language.rs`. Um teste confere se os textos cabem nas telas.

### Desempenho

Tocar música deve gastar pouca bateria e pouca memória. Oito coisas cuidam disso:

- **Pacotes inteiros.** O decodificador enche uma fila de um segundo e dorme até
  metade dela tocar. O som passa por ela em blocos, nunca amostra por amostra.
- **SIMD.** O que precisa olhar cada amostra ou cada pixel usa
  [`std::simd`](https://doc.rust-lang.org/std/simd): o volume, a junção dos dois
  canais e a troca da taxa de amostragem ([`src/simd.rs`](src/simd.rs)), e a cor
  principal das capas ([`src/cover.rs`](src/cover.rs)). O mesmo código vira NEON no
  celular e SSE no computador.
- **Tela parada.** A interface só é desenhada de novo quando algo nela muda, e monta
  só o que está à vista. Com uma música tocando, isso é quando a barra anda um ponto, o
  segundo muda ou a letra passa de linha, e não a cada bloco de som
  ([`src/app.rs`](src/app.rs)). Quem dá o ritmo das animações é o monitor. O Windows não
  espera por ele quando o monitor está desligado ou outra janela cobre o app, e aí o
  próprio app conta o tempo ([`src/window.rs`](src/window.rs)).
- **Sem cópias à toa.** Uma música está em vários lugares ao mesmo tempo: na lista, na
  fila, no player, na biblioteca. Na memória ela é uma só, e as listas e os textos
  também são divididos ([`src/models.rs`](src/models.rs)). Uma resposta do YouTube é lida
  no próprio texto em que chega ([`src/answer.rs`](src/answer.rs)), e cada texto da tela
  é montado uma vez, não a cada quadro ([`src/app/words.rs`](src/app/words.rs)). O Clippy
  recusa clones que sobram, e testes percorrem as telas e os toques e falham se algo que
  já existe for copiado.
- **Memória sob medida.** Todas as letras são desenhadas numa só figura, que o egui esvazia
  quando enche ([`src/app/letters.rs`](src/app/letters.rs)). Ela começa com a menor largura
  que ele aceita, e só dobra se as letras de uma página sozinha não couberem, como as de
  uma música em chinês. As capas fora de vista ocupam no máximo o que a tela mais cheia já
  ocupou. As outras voltam a ser o arquivo que chegou, mais de dez vezes menor, e são
  abertas de novo quando aparecem. O que vem da rede só pede memória quando chega.
- **Direto na placa de vídeo.** O app desenha a janela com Direct3D 11 no Windows e com
  OpenGL ES no Android ([`src/window.rs`](src/window.rs)), que todo celular tem. Vulkan
  falta em um de cada onze. O egui monta duas listas para cada pedaço da tela, e são
  dezenas. Aqui são duas para o quadro todo ([`src/window/frame.rs`](src/window/frame.rs)):
  montá-las leva até um terço menos tempo, e cada uma vai para a placa de uma vez. No
  Windows sem placa de vídeo ou sem o driver dela, quem desenha é o processador. No
  Android, o desenhista do próprio sistema nem é carregado.
- **Nada na placa de vídeo para quem não olha.** Com a janela minimizada ou fechada, ou
  com o app em segundo plano no celular, todas as capas voltam a ser arquivos, e a placa
  devolve a memória delas. No Android vai junto tudo o que o driver guarda para o app. No
  primeiro quadro da volta, elas já estão no lugar.
- **Poucos fios, que ficam.** Capas, som e disco dividem as mesmas linhas de execução, e só
  se abre uma capa por processador de cada vez ([`src/engine.rs`](src/engine.rs)). Criar
  uma leva tempo.

O que cada forma de desenhar pesa na memória do Windows, com a mesma tela:

| Início, com uma RTX 5050 | App | Placa de vídeo |
|---|---|---|
| OpenGL, do egui | 137 MB | 57 MB |
| DirectX 12, do egui (wgpu) | 358 MB | 257 MB |
| Direct3D 11, do app | 100 MB | 50 MB |

No Android conta mais a memória com a música tocando e o app fora da tela. O ANGLE é o
OpenGL ES dos celulares mais novos, feito sobre o Vulkan:

| Tocando em segundo plano, num emulador | OpenGL ES, do egui | OpenGL ES, do app |
|---|---|---|
| Android 11 | 47 MB | 41 MB |
| Android 17 | 43 MB | 35 MB |
| Android 17 com ANGLE | 61 MB | 51 MB |

As contas do som, com e sem SIMD:

| Num Ryzen 7 5700X3D | Laço comum | `std::simd` |
|---|---|---|
| Volume, 20 ms de som | 729 ns | 188 ns |
| Junção dos canais, 20 ms de som | 168 ns | 127 ns |
| Filtro da taxa de amostragem, cada amostra | 80 ns | 19 ns |

O que mais pesa é decodificar, e as bibliotecas que fazem isso já têm o próprio
SIMD. Nesse computador, um segundo de música leva 2,5 ms em Opus e 0,4 ms em AAC.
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
que não tem o limite de consultas por hora da API do GitHub.

O que ele baixa é um `update-….br`: a versão nova só para aquele sistema e processador,
compactada com Brotli. No Android são 6 MB, contra os 36 MB do `Sonzeira.apk`, que serve
para dois processadores. O app o descompacta enquanto chega e confere o resultado. O
código está em [`src/updater.rs`](src/updater.rs).

No Windows, o app troca o próprio arquivo e abre de novo. No Android, quem troca é o
instalador do sistema, que só aceita um APK assinado com a mesma chave. Quando termina,
ele chama a versão nova, e o
[`UpdateReceiver.java`](java/com/esound/rs/UpdateReceiver.java) leva de volta ao app.

## Compilar

O projeto usa [`std::simd`](https://doc.rust-lang.org/std/simd), que só existe no
Rust nightly. O `rust-toolchain.toml` fixa a versão, e o
[rustup](https://rustup.rs) a instala sozinho na primeira vez.

### Computador

Precisa de rustup, CMake e Ninja. No Linux, também dos arquivos de desenvolvimento do ALSA,
que no Debian e no Ubuntu estão no pacote `libasound2-dev`.

```bash
cargo run --release
```

### Android

O script foi feito para o Git Bash no Windows. Precisa do Android SDK com um NDK e
build-tools 35 ou mais novas, JDK 17, CMake, Ninja, Python 3 e cargo-apk2 1.4 ou mais
novo. Ele procura o SDK em `ANDROID_HOME`, ou em `C:\Android\sdk`, e usa o NDK mais novo
que encontrar lá. `ANDROID_NDK_ROOT` escolhe outro. O testado é o 27.3.13750724.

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

O script compila o APK e o `.exe`, compacta os arquivos `update-….br`, escreve o
`latest.json` e cria a release. Num fork, troque também `repository` no `Cargo.toml`: é
lá que o app procura atualizações.

## Código

```
src/
  app.rs          telas, miniplayer, diálogos e estado
  app/            prateleiras, páginas de artistas e podcasts, player em tela
                  cheia, busca na biblioteca, textos da tela e testes da interface
  engine.rs       tarefas de rede e disco, e os eventos para a interface
  search.rs       o que a busca mostra
  youtube.rs      YouTube e YouTube Music: busca, tipos, rádio e áudio
  youtube/        leitura das páginas e listas do YouTube Music
  answer.rs       o JSON das respostas, lido sem copiar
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
  language.rs     os textos do app em cada idioma
  language/       um arquivo por idioma
  window.rs       a janela no Windows e no Android
  window/         os quadros, e a placa de vídeo com Direct3D 11 ou OpenGL ES
  tray.rs         o ícone ao lado do relógio do Windows, e um só processo por biblioteca
  updater.rs      atualização
java/             o que o Android exige em Java: atividade, serviço e avisos do sistema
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
