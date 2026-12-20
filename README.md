# Steam Art Adder

Programa para Windows que adiciona jogos de **fora da Steam** à sua biblioteca e baixa **automaticamente** as imagens (capas, logo, etc.) do [SteamGridDB](https://www.steamgriddb.com), para que eles fiquem com a mesma aparência dos jogos comprados na Steam.

Sem precisar baixar capa por capa e configurar tudo na mão.

## Download

1. Vá na aba **[Releases](../../releases)** deste repositório.
2. Baixe o arquivo **`steam_art_adder v2.zip`**.
3. Extraia o zip (botão direito, **Extrair tudo**). Dentro dele está o `steam_art_adder.exe`.
4. Abra o `steam_art_adder.exe`. Não precisa instalar nada.

**Requisitos:** Windows, Steam instalada (já aberta e com login feito pelo menos uma vez), internet e uma chave gratuita da API do SteamGridDB (veja abaixo).

> **O Windows mostrou "O Windows protegeu seu computador"?** Isso acontece porque o programa não tem assinatura digital paga. Clique em **Mais informações** e depois em **Executar assim mesmo**. O código-fonte completo está neste repositório, então você pode conferir o que ele faz ou compilar você mesmo.

## O que ele faz

- **Adiciona jogos à Steam:** arraste um `.exe` (ou uma pasta inteira) para a janela.
- **Baixa as imagens sozinho:** capa vertical, capa horizontal, hero (imagem de fundo), logo e ícone.
- **Deixa você escolher a arte:** por padrão usa a imagem mais bem avaliada, mas dá para ver as miniaturas e escolher outra para cada tipo.
- **Aceita pastas:** se a pasta for de um jogo, acha o `.exe` principal; se for uma pasta com vários jogos, acha o de cada um (ignora instaladores e outros executáveis que não são o jogo).
- **Remove jogos da Steam:** uma aba lista os jogos de fora da Steam da sua biblioteca, e você marca os que quer tirar (o atalho e as imagens são apagados; os arquivos do jogo no PC não são mexidos).
- **Cuida da Steam para você:** se ela estiver aberta, o programa pede para fechar, salva as mudanças e oferece reabrir no final.
- **Faz backup:** antes de alterar, copia o arquivo de atalhos para `shortcuts.vdf.bak`.

## Como usar

1. Crie uma conta no [SteamGridDB](https://www.steamgriddb.com) (login com a Steam) e pegue sua **chave de API** gratuita em *Preferences → API*:  
   <https://www.steamgriddb.com/profile/preferences/api>
2. Abra o `steam_art_adder.exe` e cole a chave no campo do topo (ela fica salva para as próximas vezes).
3. Arraste os `.exe` dos jogos (ou uma pasta) para a janela. O programa procura cada jogo no SteamGridDB; se achar o jogo errado, use **Trocar jogo**.
4. (Opcional) Clique em **Escolher arte** para trocar alguma imagem.
5. Clique em **Adicionar à Steam**. Pronto: abra a Steam e os jogos estarão na biblioteca, com as imagens.

Para **remover** jogos, vá na aba **Na Steam (remover)**, marque os jogos e clique em remover.

> A chave da API fica salva em `%APPDATA%\steam_art_adder\key.txt`. Também é possível usar a variável de ambiente `STEAMGRIDDB_KEY`.

## Problemas comuns

- **Os jogos não apareceram na Steam:** confira se a Steam foi fechada durante o processo (o programa faz isso com a sua confirmação) e abra-a de novo.
- **"Chave da API inválida":** copie a chave de novo na página do SteamGridDB e cole no campo do topo.
- **Achou o jogo errado ou ficou sem imagem:** use **Trocar jogo** para buscar pelo nome certo.
- **Quer desfazer:** use a aba **Na Steam (remover)**, ou restaure o `shortcuts.vdf.bak` (na pasta `Steam\userdata\<id>\config`) renomeando-o para `shortcuts.vdf` com a Steam fechada.

## Para desenvolvedores: como compilar

Você precisa do [Rust](https://www.rust-lang.org/tools/install) instalado.

```
cargo build --release
```

O executável fica em `target/release/steam_art_adder.exe`.

Também existe um workflow do GitHub Actions (`.github/workflows/build.yml`) que compila o `.exe` automaticamente. Depois que ele rodar, o arquivo fica disponível na aba **Actions**, em **Artifacts**.

### Como funciona (resumo)

- Os jogos de fora da Steam ficam no arquivo `shortcuts.vdf`, dentro da pasta da sua conta em `Steam\userdata\<id>\config`. O programa lê e grava esse arquivo (formato binário VDF).
- As imagens são salvas na pasta `grid` ao lado dele, com o nome baseado no ID do atalho (calculado a partir do caminho do `.exe` e do nome do jogo), que é como a Steam encontra as imagens.
- As imagens vêm da API do SteamGridDB.

## Avisos

- A Steam precisa estar **fechada** para as mudanças serem salvas.
- Feito e testado pensando em **Windows**.
- Este projeto não é afiliado à Valve, à Steam nem ao SteamGridDB.
- O programa altera arquivos da Steam. O backup `shortcuts.vdf.bak` é criado a cada uso, mas use por sua conta e risco.

## Sobre o desenvolvimento

Este programa foi feito com a ajuda do **Claude**, a IA da [Anthropic](https://www.anthropic.com). Eu defini o que queria, pedi cada função, testei no meu PC e fui pedindo as melhorias; o Claude escreveu o código (primeiro uma versão em Python, depois a versão em Rust, de terminal e por fim com janela) e foi corrigindo conforme os problemas apareciam.
