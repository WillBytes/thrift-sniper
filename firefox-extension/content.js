(() => {
    const BASE_URL = "http://127.0.0.1:8090/instagram";
    const IG_APP_ID = "936619743392459";

    const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

    function getCookie(name) {
        const match = document.cookie.match(new RegExp(`(?:^|; )${name}=([^;]*)`));
        return match ? decodeURIComponent(match[1]) : "";
    }

    async function imageToBase64(url) {
        const resp = await fetch(url);
        const blob = await resp.blob();
        return await new Promise((resolve, reject) => {
            const reader = new FileReader();
            reader.onloadend = () => resolve(reader.result);
            reader.onerror = reject;
            reader.readAsDataURL(blob);
        });
    }

    async function fetchLatestPost(username) {
        const url = `https://www.instagram.com/api/v1/users/web_profile_info/?username=${encodeURIComponent(username)}`;
        const resp = await fetch(url, {
            credentials: "include",
            headers: {
                "x-ig-app-id": IG_APP_ID,
                "x-requested-with": "XMLHttpRequest",
            },
        });
        if (!resp.ok) return null;

        const json = await resp.json();
        const edges = json?.data?.user?.edge_owner_to_timeline_media?.edges;
        if (!edges || edges.length === 0) return null;

        const node = edges[0].node;
        const caption = node.edge_media_to_caption?.edges?.[0]?.node?.text || null;

        const children = node.edge_sidecar_to_children?.edges;
        const imageUrls =
            children && children.length > 0
                ? children.map((c) => c.node.display_url).filter(Boolean)
                : [node.display_url].filter(Boolean);

        return {
            mediaId: node.id,
            shortcode: node.shortcode,
            postUrl: `https://www.instagram.com/p/${node.shortcode}/`,
            caption,
            imageUrls,
        };
    }

    async function postDirectComment(mediaId, replyText) {
        const csrf = getCookie("csrftoken");
        const body = new URLSearchParams({ comment_text: replyText });
        const resp = await fetch(
            `https://www.instagram.com/api/v1/web/comments/${mediaId}/add/`,
            {
                method: "POST",
                credentials: "include",
                headers: {
                    "content-type": "application/x-www-form-urlencoded",
                    "x-csrftoken": csrf,
                    "x-ig-app-id": IG_APP_ID,
                    "x-requested-with": "XMLHttpRequest",
                },
                body: body.toString(),
            }
        );
        return resp.ok;
    }

    async function handleJob(job) {
        const post = await fetchLatestPost(job.username);
        if (!post || post.imageUrls.length === 0) return;

        // Fetch & score ALL carousel slides concurrently across Rust's multi-core worker pool!
        let commented = false;

        await Promise.all(
            post.imageUrls.map(async (imgUrl, i) => {
                try {
                    const base64 = await imageToBase64(imgUrl);
                    if (commented) return;

                    const resp = await fetch(`${BASE_URL}/drop`, {
                        method: "POST",
                        headers: { "Content-Type": "application/json" },
                        body: JSON.stringify({
                            event_id: `${post.mediaId}_${i}`,
                            account: `@${job.username}`,
                            caption: post.caption,
                            post_url: post.postUrl,
                            image_base64: base64,
                        }),
                    });
                    if (!resp.ok || commented) return;

                    const data = await resp.json();
                    if (!data.matched || commented) return;
                    commented = true;

                    const label = data.label || "Saved item";
                    const reply = data.reply_text || "Quero";

                    if (data.auto_comment) {
                        if (data.delay_ms > 0) {
                            await sleep(data.delay_ms);
                        }
                        const posted = await postDirectComment(post.mediaId, reply);
                        await fetch(`${BASE_URL}/confirmed`, {
                            method: "POST",
                            headers: { "Content-Type": "application/json" },
                            body: JSON.stringify({ label, reply_text: reply, posted }),
                        }).catch(() => {});

                        if (!posted) {
                            window.open(post.postUrl, "_blank");
                        }
                    }
                } catch {
                    // Ignore individual slide network errors
                }
            })
        );
    }

    async function longPollLoop() {
        while (true) {
            try {
                const resp = await fetch(`${BASE_URL}/next-job`);
                if (resp.status === 200) {
                    const job = await resp.json();
                    if (job && job.username) {
                        handleJob(job); // Non-blocking: immediately keep listening for next drop
                    }
                } else if (resp.status === 204) {
                    continue;
                } else {
                    await sleep(2000);
                }
            } catch {
                await sleep(3000);
            }
        }
    }

    longPollLoop();
})();