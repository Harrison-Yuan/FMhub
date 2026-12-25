/*
 * 红果短剧（hongguoduanju.com）官网公开源。
 *
 * 走官网面向普通访客的 SSR 页面：
 *   - 分类 /category/{real-drama|comic-drama|ai-drama}?page=N
 *   - 榜单 /rank/{hot-drama|hot-real-drama|hot-comic-drama|hot-ai-drama}?page=N
 *   - 详情 /detail?series_id={id}（或 /player/{id}）
 *   - 播放 /api/video/protected/fallback-play-info（返回当前公开分集的完整 360P MP4）
 *
 * 已知边界：官网只公开每部剧的前几集（vid_list 即公开分集），
 * 其余剧集与完整剧集列表在红果 App 内，需要客户端签名接口，不在本插件范围内。
 * 官网搜索接口带浏览器签名校验，这里改为「本地片单索引」搜索：
 * 浏览过的分类/榜单会累积到插件持久化缓存中，搜索时在缓存里匹配；首次搜索会先抓取
 * 三大分类首屏作为最小索引，之后随浏览自动扩充。
 */
Park.register({
  key: 'hongguo',
  name: '红果短剧',
  version: '0.1.0',
  minAppVersion: '0.13.6',
  type: 'video',
  category: 'aiDrama',
  color: '#FF4D4F',
  description: '红果短剧官网：分类、热播榜与官网公开分集（完整剧集需在红果 App 观看）',
  homepage: 'https://hongguoduanju.com',
  domains: ['hongguoduanju.com'],
  language: 'zh',
  linkPatterns: ['hongguoduanju\\.com/(?:detail\\?series_id=|player/)(\\d{1,30})'],
  idPattern: '^(\\d{1,30})$',
  network: { mode: 'native' },
  media: { mode: 'native' },
  defaultFeed: 'real-drama',
  feeds: [
    { key: 'real-drama', label: '真人剧' },
    { key: 'comic-drama', label: '漫剧' },
    { key: 'ai-drama', label: 'AI剧' },
    { key: 'hot-drama', label: '热播总榜' },
    { key: 'hot-real-drama', label: '真人热播' },
    { key: 'hot-comic-drama', label: '漫剧热播' },
    { key: 'hot-ai-drama', label: 'AI热播' },
  ],
  searchHint: '搜索已缓存的红果片单（随浏览自动扩充）',

  BASE: 'https://hongguoduanju.com',
  UA: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36',
  COVER_ASPECT: 3 / 4,
  CATEGORIES: ['real-drama', 'comic-drama', 'ai-drama'],
  RANKINGS: ['hot-drama', 'hot-real-drama', 'hot-comic-drama', 'hot-ai-drama'],
  MAX_CATALOG: 1200,

  absolute(value) {
    if (typeof value !== 'string' || !value) return '';
    const text = value.replace(/\\u002F/gi, '/').replace(/\\\//g, '/');
    try {
      const url = new URL(text, this.BASE);
      return /^https?:$/.test(url.protocol) ? url.href : '';
    } catch (_) {
      return '';
    }
  },

  clean(value) {
    return String(value == null ? '' : value)
      .replace(/<[^>]*>/g, ' ')
      .replace(/&lt;/g, '<')
      .replace(/&gt;/g, '>')
      .replace(/&quot;/g, '"')
      .replace(/&#0?39;|&apos;/g, "'")
      .replace(/&amp;/g, '&')
      .replace(/\s+/g, ' ')
      .trim();
  },

  pageNumber(value) {
    const n = Number(value);
    return Number.isSafeInteger(n) && n > 0 ? n : 1;
  },

  seriesId(value) {
    const id = String(value == null ? '' : value).trim();
    if (!/^\d{1,30}$/.test(id)) throw Park.error('NOT_FOUND', '红果短剧作品不存在');
    return id;
  },

  async html(path) {
    const res = await this.http.get(this.BASE + path, {
      headers: {
        'User-Agent': this.UA,
        Accept: 'text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8',
        'Accept-Language': 'zh-CN,zh;q=0.9',
        Referer: this.BASE + '/',
      },
    });
    if (res.status === 403 || res.status === 444) throw Park.error('BLOCKED', '红果短剧访问受限，请稍后重试');
    if (res.status === 404) throw Park.error('NOT_FOUND', '红果短剧页面不存在');
    if (!res.ok) throw Park.error('HTTP', '红果短剧请求失败', { status: res.status });
    return String(res.body || '');
  },

  /** 从 SSR 页面里读取 `_ROUTER_DATA = {...}`（按括号配对截取，不执行脚本） */
  readRouter(html) {
    const match = /(?:window\.)?_ROUTER_DATA\s*=\s*(\{)/.exec(html);
    if (!match) throw Park.error('PARSE', '红果短剧页面未返回数据');
    const start = match.index + match[0].length - 1;
    let depth = 0;
    let quoted = false;
    let escaped = false;
    for (let i = start; i < html.length; i += 1) {
      const ch = html[i];
      if (quoted) {
        if (escaped) escaped = false;
        else if (ch === '\\') escaped = true;
        else if (ch === '"') quoted = false;
      } else if (ch === '"') {
        quoted = true;
      } else if (ch === '{') {
        depth += 1;
      } else if (ch === '}') {
        depth -= 1;
        if (depth === 0) {
          try {
            return JSON.parse(html.slice(start, i + 1));
          } catch (_) {
            throw Park.error('PARSE', '红果短剧页面数据解析失败');
          }
        }
      }
    }
    throw Park.error('PARSE', '红果短剧页面数据不完整');
  },

  loaderData(html) {
    const router = this.readRouter(html);
    return (router && router.loaderData) || {};
  },

  mapSeries(raw) {
    const id = String(raw && raw.series_id != null ? raw.series_id : '');
    if (!/^\d{1,30}$/.test(id)) return null;
    const title = this.clean(raw.series_name);
    if (!title) return null;
    const total = Number(raw.episode_cnt) || 0;
    const subtitle = this.clean(raw.episode_right_text || '') || (total > 0 ? `全${total}集` : '');
    const tags = Array.isArray(raw.tags)
      ? raw.tags.filter((t) => typeof t === 'string' && t.trim()).slice(0, 6)
      : [];
    const rating = Number(raw.rating);
    return {
      id,
      title,
      cover: this.absolute(raw.series_cover),
      coverAspect: this.COVER_ASPECT,
      subtitle,
      rating: Number.isFinite(rating) && rating > 0 ? rating : null,
      tags,
      description: this.clean(raw.series_intro || ''),
    };
  },

  parseCategory(html, page) {
    const loader = this.loaderData(html);
    let data = null;
    for (const value of Object.values(loader)) {
      if (value && Array.isArray(value.recommendList)) {
        data = value;
        break;
      }
    }
    if (!data) throw Park.error('PARSE', '红果短剧列表解析失败');
    const seen = new Set();
    const items = [];
    for (const raw of data.recommendList) {
      const item = this.mapSeries(raw);
      if (!item || seen.has(item.id)) continue;
      seen.add(item.id);
      items.push(item);
    }
    const pager = data.pagination || {};
    const current = Number(pager.pageNum) || page;
    const totalPages = Number(pager.totalPages) || current;
    return {
      items,
      page: current,
      totalPages,
      total: Number(pager.total) || items.length,
      hasNext: items.length > 0 && current < totalPages,
    };
  },

  parseRank(html, feed, page) {
    const loader = this.loaderData(html);
    const entry = loader[`rank_${feed}/page`];
    const data = entry && entry.content;
    const rankList = data && Array.isArray(data.rankList) ? data.rankList : [];
    if (!rankList.length) throw Park.error('PARSE', '红果短剧榜单解析失败');
    const seen = new Set();
    const items = [];
    for (const raw of rankList) {
      const id = String(raw.seriesId || raw.id || '');
      if (!/^\d{1,30}$/.test(id) || seen.has(id)) continue;
      const title = this.clean(raw.title);
      if (!title) continue;
      seen.add(id);
      const total = Number(raw.episodeCount) || 0;
      const subtitle = this.clean(raw.heatText || '') || (total > 0 ? `全${total}集` : '');
      const ratingMatch = /(\d+(?:\.\d+)?)/.exec(String(raw.scoreText || ''));
      const rating = ratingMatch ? Number(ratingMatch[1]) : 0;
      items.push({
        id,
        title,
        cover: this.absolute(raw.cover),
        coverAspect: this.COVER_ASPECT,
        subtitle,
        rating: rating > 0 ? rating : null,
        tags: Array.isArray(raw.tags) ? raw.tags.filter((t) => typeof t === 'string').slice(0, 6) : [],
        description: this.clean(raw.description || ''),
      });
    }
    if (!items.length) throw Park.error('PARSE', '红果短剧榜单解析失败');
    const pager = (data && data.pagination) || {};
    const current = Number(pager.pageNum) || Number(entry && entry.pageNum) || page;
    const totalPages = Number(pager.totalPages) || current;
    return {
      items,
      page: current,
      totalPages,
      hasNext: items.length > 0 && current < totalPages,
    };
  },

  /** 把列表项记入本地片单索引（搜索用） */
  remember(items) {
    if (!Array.isArray(items) || !items.length) return;
    const catalog = Object.assign({}, this.store.get('catalog', {}));
    for (const item of items) {
      if (!item || !item.id) continue;
      catalog[item.id] = {
        id: item.id,
        t: item.title,
        c: item.cover || '',
        s: item.subtitle || '',
        r: item.rating || 0,
        g: (item.tags || []).slice(0, 4),
        d: (item.description || '').slice(0, 120),
      };
    }
    const keys = Object.keys(catalog);
    if (keys.length > this.MAX_CATALOG) {
      const trimmed = {};
      for (const key of keys.slice(keys.length - this.MAX_CATALOG)) trimmed[key] = catalog[key];
      this.store.set('catalog', trimmed);
    } else {
      this.store.set('catalog', catalog);
    }
  },

  async feed(key, req = {}) {
    const page = this.pageNumber(req && req.page);
    let result;
    if (this.RANKINGS.includes(key)) {
      const html = await this.html(`/rank/${key}${page > 1 ? `?page=${page}` : ''}`);
      result = this.parseRank(html, key, page);
    } else {
      if (!this.CATEGORIES.includes(key)) throw Park.error('CONFIG', '红果短剧分类无效');
      const html = await this.html(`/category/${key}${page > 1 ? `?page=${page}` : ''}`);
      result = this.parseCategory(html, page);
    }
    this.remember(result.items);
    return result;
  },

  /** 首次搜索时抓取三大分类前几页，建立可搜索的最小目录 */
  async seedCatalog() {
    const existing = this.store.get('catalog', {});
    if (Object.keys(existing).length >= 40) return existing;
    for (const category of this.CATEGORIES) {
      const pages = category === 'real-drama' ? 2 : 1;
      for (let page = 1; page <= pages; page += 1) {
        try {
          const html = await this.html(`/category/${category}${page > 1 ? `?page=${page}` : ''}`);
          const parsed = this.parseCategory(html, page);
          this.remember(parsed.items);
          if (!parsed.hasNext) break;
        } catch (_) {
          break; // 单个分类失败不阻塞搜索
        }
      }
    }
    return this.store.get('catalog', {});
  },

  async search(req = {}) {
    const page = this.pageNumber(req && req.page);
    const keyword = String((req && req.keyword) || '').trim();
    if (!keyword) return { items: [], page, totalPages: 0, hasNext: false };
    const catalog = await this.seedCatalog();
    const kw = keyword.toLowerCase();
    const matched = Object.values(catalog)
      .filter((row) => {
        if (!row || typeof row.t !== 'string') return false;
        if (row.t.toLowerCase().includes(kw)) return true;
        return Array.isArray(row.g) && row.g.some((tag) => String(tag).toLowerCase().includes(kw));
      })
      .sort((a, b) => {
        const aPrefix = a.t.toLowerCase().startsWith(kw) ? 0 : 1;
        const bPrefix = b.t.toLowerCase().startsWith(kw) ? 0 : 1;
        return aPrefix - bPrefix || a.t.length - b.t.length;
      });
    const pageSize = 20;
    const slice = matched.slice((page - 1) * pageSize, page * pageSize);
    return {
      items: slice.map((row) => ({
        id: row.id,
        title: row.t,
        cover: row.c,
        coverAspect: this.COVER_ASPECT,
        subtitle: row.s,
        rating: row.r || null,
        tags: row.g || [],
      })),
      page,
      totalPages: Math.ceil(matched.length / pageSize),
      total: matched.length,
      hasNext: page * pageSize < matched.length,
    };
  },

  /** 从详情页或播放页的 SSR 数据里找到 seriesDetail */
  findDetail(loader, id) {
    const candidates = [
      loader.detail_page,
      loader['player_(series_id)/page'],
      loader['player_(series_id)/(vid)/page'],
      ...Object.values(loader),
    ];
    for (const page of candidates) {
      const detail = page && page.seriesDetail;
      if (detail && String(detail.series_id) === id && Array.isArray(detail.vid_list)) return detail;
    }
    return null;
  },

  async loadSeriesDetail(id) {
    let detail = null;
    try {
      const html = await this.html(`/detail?series_id=${id}`);
      detail = this.findDetail(this.loaderData(html), id);
    } catch (_) {
      detail = null;
    }
    if (!detail) {
      const html = await this.html(`/player/${id}`);
      detail = this.findDetail(this.loaderData(html), id);
    }
    if (!detail) throw Park.error('NOT_FOUND', '红果短剧作品不存在');
    return detail;
  },

  async detail(value) {
    const id = this.seriesId(value);
    const sd = await this.loadSeriesDetail(id);
    const vids = sd.vid_list
      .map((vid) => String(vid))
      .filter((vid) => /^(?:\d{1,30}|v\d+_[A-Za-z0-9_-]{8,128})$/.test(vid));
    if (!vids.length) throw Park.error('PARSE', '红果短剧未返回公开分集');
    const chapters = vids.map((vid, index) => ({ id: vid, title: `第${index + 1}集` }));
    const total = Number(sd.episode_cnt) || vids.length;
    const title = this.clean(sd.series_name) || '红果短剧';
    const tagNames = Array.isArray(sd.tags)
      ? sd.tags.filter((tag) => typeof tag === 'string' && tag.trim())
      : [];
    const intro = this.clean(sd.series_intro || '');
    const note = total > vids.length
      ? `红果官网仅公开前 ${vids.length} 集（全 ${total} 集），完整剧集需在红果 App 内观看。`
      : '';
    const description = note ? (intro ? `${note}\n${intro}` : note) : intro;
    this.remember([{
      id,
      title,
      cover: this.absolute(sd.series_cover),
      subtitle: this.clean(sd.episode_right_text || '') || `全${total}集`,
      rating: Number(sd.rating) || 0,
      tags: tagNames,
      description: intro,
    }]);
    return {
      id,
      title,
      url: `${this.BASE}/detail?series_id=${id}`,
      cover: this.absolute(sd.series_cover),
      coverAspect: this.COVER_ASPECT,
      description,
      tags: tagNames.length
        ? [{ namespace: 'tag', label: '标签', tags: tagNames.map((name) => ({ name, keyword: name })) }]
        : [],
      chapters,
      related: [],
    };
  },

  /** 从播放页 JSON-LD 里兜底解析 VideoObject.contentUrl */
  async playUrlFromPlayerPage(id, vid) {
    const html = await this.html(`/player/${id}/${vid}`);
    const scripts = html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script\s*>/gi);
    for (const match of scripts) {
      if (!/type\s*=\s*["']application\/ld\+json["']/i.test(match[1])) continue;
      let data;
      try { data = JSON.parse(match[2]); } catch (_) { continue; }
      const objects = Array.isArray(data) ? data : [data];
      for (const object of objects) {
        if (!object || object['@type'] !== 'VideoObject') continue;
        const raw = String(object.contentUrl || '');
        try {
          const url = new URL(raw.replace(/\\u002F/g, '/').replace(/\\u0026/g, '&').replace(/&amp;/g, '&'));
          if (url.protocol !== 'https:') continue;
          if (!url.pathname.startsWith(`/video/public/${vid}/`)) continue;
          if (url.origin !== this.BASE) continue;
          url.searchParams.delete('Range');
          return url.href;
        } catch (_) { /* 继续找下一个 VideoObject */ }
      }
    }
    return '';
  },

  async videos(value, episodeId = '_') {
    const id = this.seriesId(value);
    let vid = String(episodeId || '');
    if (vid === '_') {
      const sd = await this.loadSeriesDetail(id);
      vid = String((sd.vid_list && sd.vid_list[0]) || '');
    }
    if (!/^(?:\d{1,30}|v\d+_[A-Za-z0-9_-]{8,128})$/.test(vid)) {
      throw Park.error('NOT_FOUND', '红果短剧分集不存在');
    }

    const requestHeaders = {
      'User-Agent': this.UA,
      Accept: 'application/json',
      'Content-Type': 'application/json',
      Referer: this.BASE + '/',
      Origin: this.BASE,
    };
    let mediaUrl = '';
    try {
      const res = await this.http.post(this.BASE + '/api/video/protected/fallback-play-info', {
        json: { item_id: vid },
        headers: requestHeaders,
        readOnly: true,
      });
      if (res.ok) {
        let payload = null;
        try { payload = res.json(); } catch (_) { payload = null; }
        if (payload && typeof payload.main_url === 'string') {
          mediaUrl = payload.main_url
            .replace(/\\u002F/g, '/')
            .replace(/\\u0026/g, '&')
            .replace(/&amp;/g, '&');
        }
      }
    } catch (_) {
      mediaUrl = '';
    }

    if (!mediaUrl) {
      try {
        mediaUrl = await this.playUrlFromPlayerPage(id, vid);
      } catch (_) {
        mediaUrl = '';
      }
    }

    let target;
    try { target = new URL(mediaUrl); } catch (_) { target = null; }
    if (!target || target.protocol !== 'https:') {
      throw Park.error('NOT_FOUND', '红果短剧该分集暂无公开播放地址');
    }
    target.searchParams.delete('Range');
    return [{
      quality: 0,
      label: '标清 360P',
      url: target.href,
      headers: {
        Referer: this.BASE + '/',
        'User-Agent': this.UA,
      },
      preferred: true,
      format: 'mp4',
    }];
  },
});
