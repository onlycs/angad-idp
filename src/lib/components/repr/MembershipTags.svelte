<script lang="ts">
    import { Tag, TagSet } from "carbon-components-svelte";

    import { mkmap } from "$lib/gymnastics";
    import type { ApiState } from "$lib/network.svelte";
    import type { Application, Membership } from "$lib/wasm";

    type Props = { memberships: Membership[]; apps: ApiState<Application[]> };
    const { memberships, apps }: Props = $props();

    const by_slug = $derived(mkmap(apps.response, (it) => it.slug));
    const name = ({ slug }: { slug: string }) => by_slug.get(slug)?.name ?? slug;
    const sorted = $derived([...memberships].sort((a, b) => name(a).localeCompare(name(b))));
</script>

<div>
    <TagSet overflowMode="popover" size="md">
        {#each sorted as ship}
            <Tag type={ship.admin ? "red" : "blue"}>
                {name(ship)}
            </Tag>
        {/each}
    </TagSet>
</div>
