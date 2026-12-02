import type { StoredNostrEvent as RawEvent } from '../events.js';

const DIACRITIC_MARKS = /\p{Diacritic}/gu;
const WORD_PATTERN = /[\p{L}\p{N}][\p{L}\p{N}\p{M}]*(?:['’][\p{L}\p{N}\p{M}]+)*/gu;
const HASHTAG_PATTERN = /(?:^|\s)#([\p{L}\p{N}\p{M}_-]+)/gu;
const URL_PATTERN = /https?:\/\/[^\s)>"']+/gi;
const NOSTR_REF_PATTERN = /(?:nostr:)?(?:npub|nprofile|note|nevent|naddr)1[a-z0-9]+/gi;

const STOP_WORDS = new Set([
  'a', 'about', 'after', 'all', 'also', 'am', 'an', 'and', 'any', 'are', 'as', 'at',
  'be', 'because', 'been', 'before', 'being', 'between', 'both', 'but', 'by',
  'can', 'could', 'did', 'do', 'does', 'doing', 'done', 'down', 'during',
  'each', 'even', 'few', 'for', 'from', 'further', 'get', 'got',
  'had', 'has', 'have', 'having', 'he', 'her', 'here', 'hers', 'him', 'his', 'how',
  'if', 'in', 'into', 'is', 'it', 'its', 'just', 'like', 'may', 'me', 'more', 'most', 'my',
  'no', 'nor', 'not', 'now', 'of', 'off', 'on', 'once', 'one', 'only', 'or', 'other', 'our', 'out', 'over', 'own',
  'same', 'she', 'should', 'so', 'some', 'such',
  'than', 'that', 'the', 'their', 'them', 'then', 'there', 'these', 'they', 'this', 'those', 'through', 'to', 'too',
  'under', 'until', 'up', 'very', 'was', 'we', 'were', 'what', 'when', 'where', 'which', 'while', 'who', 'whom', 'why', 'will', 'with', 'would',
  'you', 'your', 'yours',
]);

/** High-frequency English & Nostr irregular lemmas mapped to canonical stems. */
const IRREGULAR_LEMMAS: Readonly<Record<string, string>> = {
  // Common irregular English verbs & nouns
  ate: 'eat', eaten: 'eat', eating: 'eat',
  began: 'begin', begun: 'begin', beginning: 'begin',
  better: 'good', best: 'good',
  blew: 'blow', blown: 'blow',
  bought: 'buy', buying: 'buy',
  broke: 'break', broken: 'break', breaking: 'break',
  brought: 'bring', bringing: 'bring',
  built: 'build', building: 'build', buildings: 'build',
  caught: 'catch', catching: 'catch',
  children: 'child',
  chose: 'choose', chosen: 'choose', choosing: 'choose',
  came: 'come', coming: 'come',
  dealt: 'deal', dealing: 'deal',
  did: 'do', done: 'do', doing: 'do',
  drank: 'drink', drunk: 'drink', drinking: 'drink',
  drew: 'draw', drawn: 'draw', drawing: 'draw',
  drove: 'drive', driven: 'drive', driving: 'drive',
  fell: 'fall', fallen: 'fall', falling: 'fall',
  fed: 'feed', feeding: 'feed',
  felt: 'feel', feeling: 'feel', feelings: 'feel',
  feet: 'foot',
  fought: 'fight', fighting: 'fight',
  found: 'find', finding: 'find', findings: 'find',
  flew: 'fly', flown: 'fly', flying: 'fly',
  forgot: 'forget', forgotten: 'forget',
  froze: 'freeze', frozen: 'freeze', freezing: 'freeze',
  gave: 'give', given: 'give', giving: 'give',
  gone: 'go', going: 'go', went: 'go',
  grew: 'grow', grown: 'grow', growing: 'grow',
  heard: 'hear', hearing: 'hear',
  held: 'hold', holding: 'hold',
  hid: 'hide', hidden: 'hide', hiding: 'hide',
  kept: 'keep', keeping: 'keep',
  knew: 'know', known: 'know', knowing: 'know',
  led: 'lead', leading: 'lead',
  left: 'leave', leaving: 'leave',
  lent: 'lend', lending: 'lend',
  lit: 'light', lighting: 'light',
  lost: 'lose', losing: 'lose',
  made: 'make', making: 'make',
  meant: 'mean', meaning: 'mean',
  men: 'man',
  met: 'meet', meeting: 'meet', meetings: 'meet',
  mice: 'mouse',
  paid: 'pay', paying: 'pay', payments: 'pay', payment: 'pay',
  people: 'person',
  ran: 'run', running: 'run', runner: 'run', runners: 'run',
  ridden: 'ride', rode: 'ride', riding: 'ride',
  risen: 'rise', rose: 'rise', rising: 'rise',
  said: 'say', saying: 'say',
  sang: 'sing', sung: 'sing', singing: 'sing',
  sank: 'sink', sunk: 'sink',
  sat: 'sit', sitting: 'sit',
  saw: 'see', seen: 'see', seeing: 'see',
  sent: 'send', sending: 'send',
  shook: 'shake', shaken: 'shake',
  shone: 'shine', shining: 'shine',
  shot: 'shoot', shooting: 'shoot',
  shown: 'show', showed: 'show', showing: 'show',
  slept: 'sleep', sleeping: 'sleep',
  sold: 'sell', selling: 'sell',
  spent: 'spend', spending: 'spend',
  spoke: 'speak', spoken: 'speak', speaking: 'speak',
  stood: 'stand', standing: 'stand',
  stole: 'steal', stolen: 'steal', stealing: 'steal',
  stuck: 'stick', sticking: 'stick',
  struck: 'strike', striking: 'strike',
  swam: 'swim', swum: 'swim', swimming: 'swim',
  taught: 'teach', teaching: 'teach',
  teeth: 'tooth',
  thought: 'think', thinking: 'think',
  threw: 'throw', thrown: 'throw', throwing: 'throw',
  told: 'tell', telling: 'tell',
  took: 'take', taken: 'take', taking: 'take',
  understood: 'understand', understanding: 'understand',
  woke: 'wake', woken: 'wake', waking: 'wake',
  women: 'woman',
  won: 'win', winning: 'win', winner: 'win', winners: 'win',
  wore: 'wear', worn: 'wear', wearing: 'wear',
  worse: 'bad', worst: 'bad',
  wrote: 'write', written: 'write', writing: 'write', writer: 'write', writers: 'write',
  // Nostr & Bitcoin domain lemmas
  bitcoins: 'bitcoin', btc: 'bitcoin',
  satoshis: 'satoshi', sats: 'satoshi',
  zaps: 'zap', zapped: 'zap', zapping: 'zap', zapper: 'zap',
  nostriches: 'nostrich',
  relays: 'relay', relaying: 'relay', relayed: 'relay',
  wallets: 'wallet',
  npubs: 'npub', nsecs: 'nsec',
  cryptocurrencies: 'cryptocurr', cryptocurrency: 'cryptocurr',
  decentralized: 'decentr', decentralize: 'decentr', decentralizing: 'decentr', decentralization: 'decentr',
  censorship: 'censor', censored: 'censor', censoring: 'censor',
  encryption: 'encrypt', encrypted: 'encrypt', encrypting: 'encrypt',
  authentication: 'authent', authenticated: 'authent', authenticating: 'authent',
  verification: 'verifi', verified: 'verifi', verifying: 'verifi',
  synchronization: 'sync', synchronized: 'sync', syncing: 'sync', synced: 'sync',
  programming: 'program', programmed: 'program', programmer: 'program', programmers: 'program',
  developers: 'develop', developer: 'develop', developing: 'develop', developed: 'develop', development: 'develop',
  photographs: 'photograph', photography: 'photograph', photographer: 'photograph', photographers: 'photograph', photos: 'photo',
  videos: 'video',
  articles: 'articl',
  podcasts: 'podcast',
  communities: 'commun', community: 'commun',
};

const SUFFIX_STEP_1: ReadonlyArray<readonly [string, string]> = [
  ['ational', 'ate'],
  ['tional', 'tion'],
  ['ization', 'ize'],
  ['isation', 'ize'],
  ['fulness', 'ful'],
  ['ousness', 'ous'],
  ['iveness', 'ive'],
  ['biliti', 'ble'],
  ['bility', 'ble'],
  ['logies', 'log'],
  ['logy', 'log'],
  ['encies', 'enc'],
  ['ancies', 'anc'],
  ['ments', ''],
  ['ment', ''],
  ['nesses', ''],
  ['ness', ''],
  ['ities', ''],
  ['ity', ''],
  ['ations', ''],
  ['ation', ''],
  ['ators', ''],
  ['ator', ''],
  ['ables', ''],
  ['able', ''],
  ['ibles', ''],
  ['ible', ''],
  ['isms', ''],
  ['ism', ''],
  ['ists', ''],
  ['ist', ''],
  ['ings', ''],
  ['ing', ''],
  ['ies', 'y'],
  ['ied', 'y'],
  ['sses', 'ss'],
  ['ches', 'ch'],
  ['shes', 'sh'],
  ['xes', 'x'],
  ['zes', 'z'],
  ['ers', ''],
  ['est', ''],
  ['ful', ''],
  ['less', ''],
  ['ous', ''],
  ['ive', ''],
  ['ize', ''],
  ['ise', ''],
  ['ly', ''],
  ['ed', ''],
  ['er', ''],
  ['es', ''],
];

const DOUBLE_CONSONANT_END = /([bcdfghjklmnpqrstvwxz])\1$/;
const HAS_VOWEL = /[aeiouy]/;

export function foldDiacritics(input: string): string {
  return input.normalize('NFKD').replace(DIACRITIC_MARKS, '').normalize('NFKC').toLowerCase();
}

/** Deterministic, zero-dependency English stemmer + irregular lemmatizer + diacritic folder. */
export function stemAndLemmatizeToken(raw: string): string {
  const cleaned = foldDiacritics(raw).replace(/['’]s$/u, '').replace(/^#+/, '').trim();
  if (cleaned.length < 3 || /^\d+$/.test(cleaned)) {
    return cleaned;
  }
  const irregular = IRREGULAR_LEMMAS[cleaned];
  if (irregular) {
    return irregular;
  }
  // Only apply English suffix rules to ASCII-letter words so CJK/Cyrillic/Arabic/etc.
  // keep their diacritic-folded exact token cleanly.
  if (!/^[a-z]+$/.test(cleaned)) {
    return cleaned;
  }
  let word = cleaned;
  if (word.length > 4 && word.endsWith('s') && !word.endsWith('ss') && !word.endsWith('us') && !word.endsWith('is')) {
    const singular = word.slice(0, -1);
    const singularIrregular = IRREGULAR_LEMMAS[singular];
    if (singularIrregular) {
      return singularIrregular;
    }
  }
  for (const [suffix, replacement] of SUFFIX_STEP_1) {
    if (word.endsWith(suffix)) {
      const base = word.slice(0, -suffix.length);
      if (base.length >= 3 && HAS_VOWEL.test(base)) {
        word = base + replacement;
        if (DOUBLE_CONSONANT_END.test(word) && !/[lsz]$/.test(word) && word.length > 3) {
          word = word.slice(0, -1);
        }
        break;
      }
    }
  }
  if (word.length > 3 && word.endsWith('s') && !word.endsWith('ss') && !word.endsWith('us') && !word.endsWith('is')) {
    word = word.slice(0, -1);
  }
  if (word.length > 4 && word.endsWith('e') && !/[aeiouy]e$/.test(word)) {
    word = word.slice(0, -1);
  }
  return IRREGULAR_LEMMAS[word] ?? word;
}

/** Extract deduplicated stem tokens that differ from the exact surface token for the `stems` index field. */
export function extractStemTokens(texts: readonly string[], limit = 256): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of texts) {
    if (!raw) {continue;}
    WORD_PATTERN.lastIndex = 0;
    const normalized = raw.normalize('NFKC').toLowerCase().replace(/’/g, "'");
    for (const match of normalized.matchAll(WORD_PATTERN)) {
      if (out.length >= limit) {return out;}
      const surface = match[0];
      if (!surface || surface.length < 3 || STOP_WORDS.has(surface)) {continue;}
      const stem = stemAndLemmatizeToken(surface);
      if (stem.length >= 3 && stem !== surface && !STOP_WORDS.has(stem) && !seen.has(stem)) {
        seen.add(stem);
        out.push(stem);
      }
    }
  }
  return out;
}

export const POST_SEARCH_TOPICS = [
  'bitcoin', 'lightning', 'nostr', 'programming', 'ai', 'privacy', 'security', 'opensource',
  'hardware', 'photography', 'art', 'music', 'video', 'gaming', 'science', 'economics',
  'politics', 'news', 'food', 'travel', 'sports', 'health', 'books', 'marketplace', 'memes',
] as const;

export type PostSearchTopic = (typeof POST_SEARCH_TOPICS)[number];

interface TopicRule {
  topic: PostSearchTopic;
  /** High-precision tags or words (1 match suffices). */
  strong: ReadonlySet<string>;
  /** Supporting words (2 distinct matches suffice). */
  support: ReadonlySet<string>;
  /** Hostnames/substrings in URLs that strongly signal this topic. */
  domains?: readonly string[];
  /** Nostr event kinds that directly imply this topic. */
  kinds?: readonly number[];
}

const TOPIC_RULES: readonly TopicRule[] = [
  {
    topic: 'bitcoin',
    strong: new Set(['bitcoin', 'btc', 'satoshi', 'sats', 'hodl', 'mempool', 'halving', 'utxo', 'taproot', 'multisig', 'selfcustody', 'coldcard', 'sparrowwallet', 'bitcoiner', 'bitcoiners', 'stackingsats', 'soundmoney', 'hyperbitcoinization']),
    support: new Set(['mining', 'miner', 'hashrate', 'blockchain', 'node', 'seed', 'wallet', 'coin', 'block', 'fee', 'fees', 'ledger', 'custody', 'fiat', 'proof']),
    domains: ['mempool.space', 'bitcoinmagazine.com', 'stacker.news', 'bitcoiner.guide'],
  },
  {
    topic: 'lightning',
    strong: new Set(['lightning', 'lnurl', 'bolt11', 'bolt12', 'cashu', 'ecash', 'fedimint', 'zapathon', 'alby', 'phoenixwallet', 'zeusln', 'lnd', 'corelightning', 'cln', 'eclair']),
    support: new Set(['zap', 'zaps', 'zapped', 'zapping', 'invoice', 'channel', 'channels', 'liquidity', 'mint', 'mints', 'routing', 'sats', 'payment']),
    domains: ['getalby.com', 'amboss.space', '1ml.com', 'cashu.space'],
  },
  {
    topic: 'nostr',
    strong: new Set(['nostr', 'nostrich', 'nostriches', 'hashtree', 'blossom', 'damus', 'amethyst', 'coracle', 'yakihonne', 'snort', 'primal', 'iris', 'nip05', 'nip07', 'nip19', 'nip46', 'nip50', 'nip57', 'nip65', 'nostrdev', 'asknostr', 'grownostr']),
    support: new Set(['relay', 'relays', 'npub', 'nsec', 'nevent', 'naddr', 'zaps', 'wot', 'pubkey', 'client', 'decentralized', 'protocol', 'signer']),
    domains: ['njump.me', 'nostr.com', 'nostr.band', 'iris.to', 'primal.net', 'coracle.social', 'yakihonne.com'],
  },
  {
    topic: 'programming',
    strong: new Set(['rustlang', 'typescript', 'javascript', 'python', 'golang', 'solidity', 'ziglang', 'webassembly', 'wasm', 'kubernetes', 'devops', 'svelte', 'sveltekit', 'reactjs', 'nextjs', 'postgresql', 'sqlite', 'lmdb', 'neovim', 'programming', 'coding', 'softwareengineering']),
    support: new Set(['rust', 'code', 'compiler', 'debug', 'debugging', 'refactor', 'algorithm', 'database', 'linux', 'git', 'github', 'commit', 'branch', 'api', 'sdk', 'docker', 'server', 'backend', 'frontend', 'cli', 'kernel', 'library', 'crate', 'npm', 'cargo', 'developer', 'dev', 'software', 'bug']),
    domains: ['github.com', 'gitlab.com', 'crates.io', 'npmjs.com', 'stackoverflow.com', 'docs.rs'],
  },
  {
    topic: 'ai',
    strong: new Set(['llm', 'llms', 'chatgpt', 'openai', 'anthropic', 'claude', 'deepseek', 'mistral', 'llama3', 'qwen', 'onnx', 'huggingface', 'stablediffusion', 'midjourney', 'neuralnetwork', 'machinelearning', 'deeplearning', 'artificialintelligence', 'openweights']),
    support: new Set(['ai', 'model', 'models', 'transformer', 'inference', 'weights', 'prompt', 'prompts', 'agent', 'agents', 'embedding', 'embeddings', 'training', 'finetune', 'gpu', 'cuda', 'benchmark', 'token', 'tokens', 'neural', 'gemini']),
    domains: ['huggingface.co', 'openai.com', 'anthropic.com'],
  },
  {
    topic: 'privacy',
    strong: new Set(['privacy', 'cypherpunk', 'cypherpunks', 'e2ee', 'grapheneos', 'monero', 'xmr', 'zcash', 'wireguard', 'mullvad', 'torproject', 'tailsos', 'selfhosted', 'selfhosting', 'surveillance', 'degoogle']),
    support: new Set(['encrypted', 'encryption', 'pgp', 'gpg', 'tor', 'onion', 'vpn', 'anonymous', 'anonymity', 'censorship', 'tracking', 'metadata', 'private', 'sovereignty', 'freedom', 'signal']),
  },
  {
    topic: 'security',
    strong: new Set(['infosec', 'cybersecurity', 'opsec', 'appsec', 'zeroday', 'malware', 'ransomware', 'phishing', 'yubikey', 'secp256k1', 'schnorr', 'cryptography']),
    support: new Set(['security', 'vulnerability', 'cve', 'exploit', 'audit', 'firewall', 'patch', 'breach', 'attack', 'sha256', 'tls', 'ssh', 'signature', 'signatures', 'key', 'keys', 'password', 'passkey']),
  },
  {
    topic: 'opensource',
    strong: new Set(['opensource', 'foss', 'floss', 'freesoftware', 'copyleft', 'agpl', 'gplv3', 'decentralized', 'p2p', 'fediverse']),
    support: new Set(['open', 'source', 'license', 'mit', 'apache', 'gpl', 'community', 'contributor', 'contributors', 'fork', 'protocol', 'federated', 'peer', 'permissionless']),
  },
  {
    topic: 'hardware',
    strong: new Set(['raspberrypi', 'riscv', 'esp32', 'arduino', 'fpga', 'homelab', '3dprinting', '3dprint', 'meshtastic', 'hamradio', 'offgrid']),
    support: new Set(['hardware', 'pcb', 'circuit', 'chip', 'semiconductor', 'cpu', 'gpu', 'nvme', 'raid', 'nas', 'solar', 'battery', 'inverter', 'antenna', 'lora', 'radio', 'solder', 'sensor', 'router', 'server']),
  },
  {
    topic: 'photography',
    strong: new Set(['photography', 'photostr', 'streetphotography', 'blackandwhite', 'monochrome', 'filmphotography', 'analogphotography', 'leica', 'fujifilm', 'aperture', 'bokeh', 'landscape', 'astrophotography']),
    support: new Set(['photo', 'photos', 'camera', 'lens', 'sony', 'nikon', 'canon', 'shutter', 'iso', 'sunset', 'sunrise', 'portrait', 'shot', 'raw', 'exposure', 'tripod']),
    kinds: [20],
  },
  {
    topic: 'art',
    strong: new Set(['artstr', 'artwork', 'digitalart', 'pixelart', 'generativeart', 'illustration', 'watercolor', 'oilpainting', 'sculpture', 'typography', 'graphicdesign']),
    support: new Set(['art', 'artist', 'painting', 'drawing', 'sketch', 'canvas', 'gallery', 'creative', 'design', 'aesthetic', 'illustration', 'ink', 'brush', 'poster']),
  },
  {
    topic: 'music',
    strong: new Set(['musicstr', 'tunestr', 'wavlake', 'synthesizer', 'podcasting', 'v4v', 'audiophile', 'hiphop', 'techno', 'ambient', 'soundtrack']),
    support: new Set(['music', 'song', 'songs', 'album', 'track', 'guitar', 'piano', 'synth', 'beats', 'jazz', 'rock', 'metal', 'concert', 'vinyl', 'playlist', 'podcast', 'band', 'vocals', 'producer', 'melody']),
    domains: ['wavlake.com', 'spotify.com', 'soundcloud.com', 'bandcamp.com', 'fountain.fm'],
  },
  {
    topic: 'video',
    strong: new Set(['livestream', 'zapstream', 'documentary', 'filmmaking', 'cinematography', 'vlog']),
    support: new Set(['video', 'videos', 'film', 'movie', 'cinema', 'youtube', 'stream', 'streaming', 'animation', 'trailer', 'episode', 'watch', 'clip']),
    domains: ['youtube.com', 'youtu.be', 'zap.stream', 'vimeo.com', 'rumble.com'],
    kinds: [21, 22],
  },
  {
    topic: 'gaming',
    strong: new Set(['gaming', 'videogames', 'indiegame', 'indiegames', 'retrogaming', 'esports', 'speedrun', 'playstation', 'nintendo', 'xbox', 'minecraft', 'boardgames']),
    support: new Set(['game', 'games', 'gamer', 'steam', 'rpg', 'fps', 'chess', 'doom', 'console', 'controller', 'multiplayer', 'quest', 'level']),
  },
  {
    topic: 'science',
    strong: new Set(['astronomy', 'astrophysics', 'neuroscience', 'biotech', 'genetics', 'quantum', 'spacex', 'nasa', 'mathematics', 'physics', 'biology', 'chemistry']),
    support: new Set(['science', 'scientific', 'research', 'paper', 'study', 'experiment', 'space', 'rocket', 'orbit', 'mars', 'fusion', 'telescope', 'universe', 'math', 'theory', 'molecule', 'climate']),
    domains: ['arxiv.org', 'nature.com', 'science.org', 'nasa.gov'],
  },
  {
    topic: 'economics',
    strong: new Set(['macroeconomics', 'austrianeconomics', 'federalreserve', 'centralbank', 'inflation', 'hyperinflation', 'stagflation', 'recession', 'treasuries']),
    support: new Set(['economics', 'economy', 'macro', 'fed', 'fiat', 'gold', 'silver', 'bonds', 'equities', 'stocks', 'tariff', 'tariffs', 'gdp', 'market', 'markets', 'finance', 'investing', 'trading', 'debt', 'interest', 'rates']),
  },
  {
    topic: 'politics',
    strong: new Set(['geopolitics', 'libertarian', 'libertarianism', 'constitution', 'freespeech', 'censorship', 'sovereignty', 'elections']),
    support: new Set(['politics', 'political', 'election', 'government', 'freedom', 'liberty', 'regulation', 'policy', 'democracy', 'war', 'peace', 'law', 'congress', 'senate', 'parliament', 'president', 'vote', 'tax', 'taxes']),
  },
  {
    topic: 'news',
    strong: new Set(['breakingnews', 'journalism', 'investigative']),
    support: new Set(['news', 'breaking', 'report', 'headline', 'headlines', 'press', 'media', 'journalist', 'dispatch', 'coverage', 'announced', 'statement']),
  },
  {
    topic: 'food',
    strong: new Set(['foodstr', 'coffeestr', 'espresso', 'sourdough', 'carnivore', 'bbq', 'ramen', 'sushi', 'barista', 'gastronomy']),
    support: new Set(['food', 'recipe', 'cooking', 'cook', 'coffee', 'steak', 'beef', 'bread', 'pizza', 'pasta', 'wine', 'beer', 'restaurant', 'kitchen', 'chef', 'breakfast', 'lunch', 'dinner', 'bake', 'baking', 'meal']),
  },
  {
    topic: 'travel',
    strong: new Set(['travelstr', 'backpacking', 'roadtrip', 'digitalnomad', 'wanderlust', 'mountaineering']),
    support: new Set(['travel', 'flight', 'airport', 'hotel', 'hiking', 'hike', 'mountain', 'mountains', 'beach', 'camping', 'nomad', 'passport', 'train', 'city', 'nature', 'outdoors', 'adventure', 'trip', 'island']),
  },
  {
    topic: 'sports',
    strong: new Set(['marathon', 'triathlon', 'weightlifting', 'powerlifting', 'crossfit', 'snowboarding', 'jiujitsu', 'bjj', 'ufc', 'mma']),
    support: new Set(['sports', 'sport', 'running', 'cycling', 'bike', 'gym', 'workout', 'fitness', 'football', 'soccer', 'basketball', 'tennis', 'golf', 'swimming', 'boxing', 'surfing', 'skiing', 'climbing', 'trail']),
  },
  {
    topic: 'health',
    strong: new Set(['biohacking', 'longevity', 'nutrition', 'meditation', 'mindfulness', 'intermittentfasting', 'wellness']),
    support: new Set(['health', 'healthy', 'sleep', 'fasting', 'sunlight', 'medicine', 'doctor', 'vitamin', 'protein', 'metabolism', 'mental', 'stress', 'recovery', 'calories', 'diet']),
  },
  {
    topic: 'books',
    strong: new Set(['bookstr', 'literature', 'audiobook', 'stoicism', 'philosophy', 'longform', 'biography']),
    support: new Set(['book', 'books', 'reading', 'read', 'novel', 'author', 'essay', 'essays', 'history', 'library', 'kindle', 'chapter', 'quote', 'writer']),
  },
  {
    topic: 'marketplace',
    strong: new Set(['shopstr', 'plebeianmarket', 'marketplace', 'forsale', 'classifieds']),
    support: new Set(['sale', 'buy', 'sell', 'shipping', 'price', 'listing', 'handmade', 'merch', 'store', 'order', 'discount', 'product']),
    domains: ['shopstr.store', 'plebeian.market'],
    kinds: [30402],
  },
  {
    topic: 'memes',
    strong: new Set(['meme', 'memes', 'memestr', 'shitpost', 'catstr', 'dogstr', 'plebchain']),
    support: new Set(['lol', 'lmao', 'funny', 'joke', 'humor', 'comedy', 'laugh', 'hilarious']),
  },
];

/** Fast, high-precision multi-label topic classifier for Nostr events. */
export function classifyPostTopics(event: Pick<RawEvent, 'kind' | 'content' | 'tags'>): PostSearchTopic[] {
  const scores = new Map<PostSearchTopic, number>();
  const addScore = (topic: PostSearchTopic, points: number) => {
    scores.set(topic, (scores.get(topic) ?? 0) + points);
  };

  for (const rule of TOPIC_RULES) {
    if (rule.kinds?.includes(event.kind)) {
      addScore(rule.topic, 4);
    }
  }

  const tagTokens = new Set<string>();
  const extraTexts: string[] = [];
  for (const tag of event.tags) {
    const [name, value] = tag;
    if (!value) {continue;}
    if (name === 't') {
      tagTokens.add(foldDiacritics(value).replace(/^#/, ''));
    } else if (name === 'title' || name === 'subject' || name === 'summary' || name === 'alt') {
      extraTexts.push(value);
    } else if (name === 'imeta') {
      for (const item of tag.slice(1)) {
        if (item.startsWith('alt ')) {extraTexts.push(item.slice(4));}
      }
    }
  }

  const rawContent = event.content.slice(0, 6_000);
  const urls: string[] = [];
  URL_PATTERN.lastIndex = 0;
  for (const match of rawContent.matchAll(URL_PATTERN)) {
    urls.push(match[0].toLowerCase());
  }

  HASHTAG_PATTERN.lastIndex = 0;
  for (const match of rawContent.matchAll(HASHTAG_PATTERN)) {
    if (match[1]) {tagTokens.add(foldDiacritics(match[1]));}
  }

  const cleanedText = [
    rawContent.replace(NOSTR_REF_PATTERN, ' ').replace(URL_PATTERN, ' '),
    ...extraTexts,
  ].join(' ');
  const contentTokens = new Set<string>();
  WORD_PATTERN.lastIndex = 0;
  for (const match of foldDiacritics(cleanedText).matchAll(WORD_PATTERN)) {
    const w = match[0];
    if (w && w.length >= 2) {contentTokens.add(w);}
  }

  for (const rule of TOPIC_RULES) {
    let points = scores.get(rule.topic) ?? 0;
    if (tagTokens.has(rule.topic)) {
      points += 4;
    }
    for (const tag of tagTokens) {
      if (rule.strong.has(tag)) {points += 3;}
      else if (rule.support.has(tag)) {points += 1.5;}
    }
    if (rule.domains && urls.length > 0) {
      for (const url of urls) {
        if (rule.domains.some((domain) => url.includes(domain))) {
          points += 3;
          break;
        }
      }
    }
    let strongHits = 0;
    let supportHits = 0;
    for (const token of contentTokens) {
      if (rule.strong.has(token)) {
        strongHits += 1;
        if (strongHits >= 2) {break;}
      } else if (rule.support.has(token)) {
        supportHits += 1;
      }
    }
    points += strongHits * 2.5;
    if (supportHits >= 2) {
      points += Math.min(4, supportHits);
    } else if (supportHits === 1 && points > 0) {
      points += 1;
    }
    if (points >= 2.5) {
      scores.set(rule.topic, points);
    }
  }

  return [...scores.entries()]
    .filter(([, score]) => score >= 2.5)
    .sort((left, right) => right[1] - left[1] || left[0].localeCompare(right[0]))
    .slice(0, 5)
    .map(([topic]) => topic);
}
