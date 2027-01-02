# Share with family and friends

This guide explains how to give other people access to your server: at home, with limits for children, and from outside over your own domain. It is for administrators.

Heya has no central sign-in. You create each account on your server, and nobody needs an account elsewhere.

## Contents

- [Accounts at home](#accounts-at-home)
- [Children](#children)
- [Friends](#friends)
- [Reach Heya from outside](#reach-heya-from-outside): [domain](#use-your-own-domain), [reverse proxy](#use-a-reverse-proxy), [private network](#use-a-private-network)

## Accounts at home

1. Open **Settings** → **Users** and press **Create account**.
2. Enter a name, and press **Generate and copy a password**.
3. Press **Create account**. A window with the rights of the account opens.
4. Under **Access**, choose its libraries, or **All libraries, also new ones**.
5. Give the person the address of the server, the name and the password.

The person can change the password under **Settings** → **Profile** → **Security**, and turn on two-step sign-in there.
To allow a television without typing a password, they open **Settings** → **Profile** → **Devices** and press **Allow a device**.

The tab **Account** of that window holds the other rights, such as requests, subtitles and corrections. [Permissions](admin.md#permissions) explains each one.

## Children

1. Create an account for the child.
2. Under **Access**, choose only the libraries that the child may open.
3. Set **Age limit for movies and shows**.
4. Leave **Also show titles without a rating** off.

Heya hides titles above the age everywhere, also in search and in Jellyfin apps. Below 18, it also hides songs that it knows to be explicit.

Books have no rating. Keep books for adults in a library of their own, and do not give it to the child.
When ratings of your country are missing or too strict, choose another country under **Settings** → **Films and TV** → **Age ratings**.

### Verification

Sign in as the child and search for a film above the age limit. Heya finds nothing.

## Friends

A friend gets an account like everybody else. Consider these settings before you share the address:

- **Libraries:** Choose single libraries. **All libraries, also new ones** also covers what you add later.
- **Quality:** Your upload speed limits how many people can watch. Set limits for everybody under **Settings** → **Network** → **From outside** → **Limits outside your home**. One account can have its own values.
- **Conversion:** Turn off **May convert video** for an account when your server is slow. It then plays only what its device can read.
- **Devices:** **Devices that play at once** limits a shared password.
- **Downloads:** **May keep media on its devices** decides whether the account can store music and download files.

Share only media that you may share. To end access, turn off **Can sign in** for the account.

## Reach Heya from outside

Choose one way. Do not open the port of Heya to the internet without HTTPS: passwords would travel in the clear.

| Way | What you need | Good for |
| --- | --- | --- |
| [Your own domain](#use-your-own-domain) | A domain, and a port that you can open at the router | Family and friends |
| [A reverse proxy](#use-a-reverse-proxy) | The same, and a proxy that you already run | Several services on one address |
| [A private network](#use-a-private-network) | An app such as Tailscale or WireGuard on each device | Yourself, and a connection without an address of its own |

Some internet providers share one public address among many homes. Nobody can open a port there. Use a private network in that case.

### Use your own domain

Heya gets a certificate from Let's Encrypt and renews it by itself. Let's Encrypt lists every domain with a certificate in public.

#### Prerequisites

- A domain, or a name below one, such as `media.example.com`. Point it at the public address of your home.
- Access to the settings of your router.

#### Procedure

1. In the settings of your router, forward TCP port 443 to the address of the server, port 3070.
2. In Heya, open **Settings** → **Network** → **From outside**.
3. Under **Your own domain**, press **Use your own domain** and enter it.
4. Agree to the terms of Let's Encrypt and press **Get a certificate**.
5. Open Heya at `https://` and your domain.
6. Under **Secure connections**, choose **Required**. At home, `http` still works.
7. Open the tab **Server addresses**. If your domain is not in the list, add it as an address for outside.

Heya can open the port itself when it does not run in a container. Press **Open port 443** in place of step 1. A question to the router rarely leaves a container.

**With a domain at Cloudflare**, Heya can get the certificate without port 443 and follow your public address when it changes. Choose **Use Cloudflare** and enter a token with **Zone Read** and **DNS Edit** for that zone only. You still need an open port to reach Heya. [HTTPS](admin.md#https) explains the choices.

#### Verification

1. Turn off Wi-Fi on a phone.
2. Open `https://` and your domain, and sign in.

On the tab **Server addresses**, **Check from outside** asks heya.media whether the port leads to your server.

#### Recovery

| What happens | What to do |
| --- | --- |
| Let's Encrypt does not reach the server | Check that the domain leads to your public address, and that port 443 leads to port 3070 of the server. |
| The domain works outside, but not at home | Your router does not send its own address back. Use the address at home there. Heya's own apps choose it by themselves. |
| The certificate works, but pages do not open | Another program uses port 443 on the router. Press **Change port and address** and use another port. |

### Use a reverse proxy

A proxy such as Caddy, nginx or Traefik holds the certificate and passes requests on to Heya. For Caddy, in the same Compose network, this is enough:

```text
media.example.com {
	reverse_proxy heya:3070
}
```

1. Let the proxy pass on WebSocket connections. Caddy and Traefik do this by themselves. nginx needs the `Upgrade` and `Connection` headers.
2. Open Heya through the proxy and sign in as administrator.
3. Open **Settings** → **Network** → **At home**. Heya names the address of the proxy and asks whether it is yours.
4. Press **Add it**, and then **Save**.

Without steps 3 and 4, Heya sees everybody at the address of the proxy. Limits and failed sign-ins then count for all of them together.

Docker can give the proxy another address when you create its container again. Look at the page again after that.
Do not write full addresses into the log of the proxy. Jellyfin and Subsonic apps send their sign-in in some of them.

#### Verification

The page says **The server sees you outside your home** with your real public address when you open it from a phone without Wi-Fi.

### Use a private network

Install Tailscale, WireGuard or a similar program on the server and on each device. Then use the address that the program gives the server, with port 3070.

Nothing is open to the internet. Heya treats the addresses of Tailscale as home, so limits for outside do not apply there.
