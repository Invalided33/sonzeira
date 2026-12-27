# Novidades

## 0.6.0

- **Atualizar é rápido e traz você de volta ao app.** A versão nova agora é baixada assim
  que o app a encontra, com 6 MB em vez de 36, e o toque em "Atualizar" só instala. Pelos
  dados móveis, ela espera o toque. No Windows, a versão nova abre em menos de um segundo.
  No Android, a primeira autorização não termina mais numa tela de configurações: o app
  volta sozinho e continua. Só no Android 8, que não o avisa, e no 11, que o encerra nessa
  hora, você ainda aperta voltar. Quando a troca acaba, ele abre de novo no Android 17 e
  até o 9. Do 10 ao 16 o sistema não deixa, e um aviso no alto da tela leva de volta com
  um toque. A passagem da 0.5.0 para esta versão ainda baixa os 36 MB.
- **Seis idiomas:** português, inglês, espanhol, francês, alemão e italiano. O app segue o
  do sistema, e o botão ao lado do escudo troca por outro na hora, sem reiniciar. Vale
  também para a notificação, o menu ao lado do relógio e o que o YouTube responde. Quem
  usa um idioma que o app não fala agora o vê em inglês.
- **Atualização que falha diz o motivo**, como falta de espaço ou um bloqueio do celular.
- **No Windows, fechar a janela não para a música.** O app vai para os ícones ocultos,
  ao lado do relógio, como o Spotify. Um clique no ícone traz a janela de volta como ela
  estava. O botão direito mostra os controles e "Sair", que encerra o app. Abrir o
  programa de novo também traz a janela, em vez de abrir outra cópia.
- **No Windows, o arquivo do app tem o ícone do Sonzeira.** O Explorer mostrava o de um
  programa qualquer. As propriedades dele agora também dizem o nome e a versão.
- **No computador, copiar e colar funciona com os outros programas.** Um nome copiado no
  navegador entra na busca com Ctrl+V. Antes, o app só colava o que se copiava nele mesmo.
- **No Android, tocar na notificação abre o app**, no player da música. E a música que
  começa com o app em segundo plano agora também tem capa na notificação.
- **No Android, os botões do fone com fio funcionam com o app na tela.** Antes, só
  funcionavam fora dela. E a tecla de parar, que não fazia nada, agora pausa.
- **Memória sob medida.** O app desenhava as letras numa figura com a largura que a placa
  de vídeo aguentasse, e chegava a pedir 10 MB de uma vez no computador e 17 MB no
  Android. Agora ela começa em meio megabyte e só cresce se uma página precisar. As capas
  fora de vista ficam compactadas, e a rede só pede memória quando os dados chegam. Num
  mesmo passeio, o que o app pede para si caiu de 12 para 8 MB no computador e de 14 para
  9 MB no Android.
- **Longe dos olhos, o app devolve as figuras.** Minimizado, ao lado do relógio ou em
  segundo plano no Android, ele solta todas as capas e as abre de novo quando você volta,
  já no primeiro quadro.
- **No Windows, a janela é desenhada com DirectX.** Antes era com OpenGL, que pesa mais
  e que um computador sem o driver da placa nem consegue abrir. A imagem é a mesma. Num
  computador com uma RTX 5050 e um monitor de 180 Hz, rolar a página ou mexer o mouse
  sobre ela gasta uns 10% de um processador, e antes passava de 70%. Com uma música
  tocando e a janela parada, o gasto caiu 38%. A memória do app no Início foi de 137 para
  100 MB, e não cresce mais a cada música. Se o driver da placa for atualizado ou travar,
  o app segue aberto e redesenha tudo.
- **No Android, o app também desenha a própria janela**, com OpenGL ES, que todo celular
  tem. A imagem é a mesma. Ao sair da tela, ele solta tudo o que o driver de vídeo guarda
  para ele, e não carrega mais o desenhista do sistema, que não usa. Tocando em segundo
  plano num emulador, a memória do app caiu de 47 para 41 MB no Android 11 e de 43 para
  35 MB no 17.
- **No Android 9, sair do app com a tela em movimento não o encerra mais.** A música
  parava junto.
- **No Android, trocar o papel de parede não encerra mais o app.** Desde o Android 12, um
  papel de parede novo muda as cores do sistema, e quem o troca todo dia ficava sem a
  música ao voltar para o app. O mesmo valia para o texto em negrito do sistema.
- **Toques que não dependem do tamanho da biblioteca.** Favoritar uma música ou mexer
  numa playlist montava o arquivo da biblioteca inteira antes de a tela continuar. Agora
  isso acontece fora dela, sem copiar a biblioteca.
- **Listas grandes sem peso.** Buscar nas favoritas ou deixar o player aberto gasta o
  mesmo com 500 ou com 20 mil músicas guardadas.
- **Buscas e páginas mais leves.** Ler uma resposta do YouTube leva de um quinto a dois
  quintos do tempo de antes e pede bem menos memória.
- **Telas mais leves.** Desenhar uma tela gasta de 7% a 13% menos processador, conforme
  a tela. No Windows e no Android, transformá-la nos triângulos que a placa de vídeo
  recebe também leva de um quinto a um terço menos tempo. As medidas são do computador,
  sem contar a placa.
- **Tocar com o app aberto gasta menos.** Quase metade das vezes em que a tela era
  desenhada com uma música tocando, nada nela tinha mudado. E a letra "rolava" sem sair do
  lugar a cada linha do começo e do fim da música. Num emulador do Android 17, sem
  ninguém tocar na tela, o app gasta 37% menos processador com a capa à vista e 63% menos
  no começo de uma letra.
- **Menos memória no Android** com títulos e letras em chinês, japonês e coreano. O app
  carregava inteira a fonte do sistema para eles, de uns 20 MB. Agora lê só o que usa.
- **Bibliotecas na versão mais nova.** Com elas, abrir uma capa leva 27% menos tempo, e
  decodificar uma música em AAC, 5% menos. Em Opus, que é o formato da maioria, custa o
  mesmo de antes. Títulos em chinês, japonês e coreano ficam na mesma linha dos outros.
- Num campo vazio, o cursor não pula mais quando se digita a primeira letra.

## 0.5.0

- **Tirar de "Continuar ouvindo".** Cada episódio dali tem um X. Ele sai da lista sem
  contar como ouvido, e continua do mesmo ponto se você o tocar de novo.
- **O que já foi ouvido tem outra cor** em todas as listas, com a palavra "Ouvido" na
  linha. Vale para o episódio que tocou até o fim e para o que você marcou. Agora dá para
  marcar qualquer episódio pelo menu, e também desmarcar. Os que você ouviu nas versões
  anteriores não ficaram registrados.
- **No computador, o app abre com a janela maximizada**, e a capa do player cresce com
  ela. F11 põe em tela cheia, sem a moldura, e ele volta a abrir assim. F11 ou Esc saem
  dela.
- **O túnel também leva a busca.** Quando o YouTube recusa a rede, a busca, as páginas, a
  rádio e o texto dos episódios passam por ele, como o áudio já passava. Com ele
  desligado, o app diz que o YouTube bloqueou a rede e oferece ligá-lo.
- **Capas inteiras.** As que não são quadradas, como as de muitos clipes, apareciam
  cortadas dos lados. Agora cabem inteiras nas listas, no miniplayer e no player.
- **Telas mais leves.** Desenhar uma tela gasta de 23% a 35% menos processador, conforme
  a tela. A medida é do computador, em 18 telas, sem contar a placa de vídeo.

## 0.4.0

- **Podcasts.** Eles aparecem no Início e na busca, com página própria e todos os
  episódios. Um episódio continua de onde você parou, também depois de fechar o
  app, e emenda no seguinte. O player ganha botões de 15 segundos e o texto do
  episódio no lugar da letra.
- **Página do artista**, com as mais tocadas, álbuns, singles, clipes, shows,
  playlists e artistas parecidos. O menu de cada música leva a ela, ao álbum ou ao
  podcast.
- **Seguir** artistas, canais e podcasts, numa aba nova da Biblioteca.
- **Lançamentos também para o lado no computador**, com botões ou arrastando com o
  mouse. No celular, o dedo que começa numa dessas filas agora também rola a página.
- **Início mais paciente.** Cada fileira aparece assim que chega, sem mexer no resto
  da página, e a que falhar tem um botão para tentar de novo. Numa conexão lenta, a
  busca espera o YouTube em vez de trocar para o Deezer depois de 6 segundos.
- **A biblioteca não se perde mais** se o aparelho desligar enquanto o app grava.
- **Gravações que só existem em AAC tocam enquanto baixam.** Antes ficavam inteiras
  na memória e só começavam no fim.
- **Gravações longas tocam inteiras.** Acima de 100 MB, cerca de 1h40, elas não
  abriam. As durações com mais de uma hora aparecem como `1:23:45`.
- **Álbuns completos.** Os que têm mais de 25 faixas apareciam cortados.
- **Capas nítidas** em qualquer tela. O app pede o tamanho que a tela precisa.
- Avançar numa música soa limpo também em MP3 de taxa muito baixa.
- A busca usa o idioma do aparelho, e o YouTube decide pelo país da conexão.
- No computador, o app lembra o volume.
- Depois de trocar de rede, o app esquece o que o YouTube recusou na anterior.
- O escudo do túnel agora fica ao lado do botão de atualizar.
- O projeto tem licença: a [0BSD](https://github.com/Invalided33/sonzeira/blob/main/LICENSE), que deixa fazer qualquer coisa com ele.

## 0.3.0

- **Busca nas favoritas e nos downloads**, pelo nome da música, do artista ou do
  álbum. Os acentos não fazem diferença.
- Os campos de busca e o de criar playlist agora são iguais em todo o app.
- No Android, o botão de voltar fecha o teclado e o campo deixa de ficar
  selecionado.
- **Menos processador para tocar.** No emulador do Android, o app gasta 53% menos
  com o miniplayer na tela, 31% menos com o player aberto e 16% menos com a tela
  apagada. No computador, gasta 55% menos.
- No Android, a próxima música começa logo que a anterior acaba. Antes podia haver
  até um segundo de silêncio.

## 0.2.1

- No Android, o app avisa que vai fechar para atualizar.

## 0.2.0

- **Atualização pelo app**: o botão no alto do Início (no computador, no fim da
  barra lateral) baixa a nova versão, confere o arquivo e instala.
- **Busca sem adivinhação**: o YouTube Music informa o que cada vídeo é. Músicas,
  clipes e shows oficiais ficam em "Músicas", e o que outras pessoas enviaram, em
  "Vídeos". Nada mais é escolhido por duração ou por palavras do título.
- A barra de rolagem não aparece mais no celular.

## 0.1.0

- Início, busca, álbuns, artistas, rádio, favoritas, playlists e downloads.
- Player em tela cheia com capa, avanço, letra sincronizada e fila editável.
- Desvios para redes em que o YouTube recusa tocar.
